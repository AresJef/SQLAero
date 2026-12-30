//! Buffered fetch ownership and one atomic position commit per output call.

#![deny(unsafe_code)]

use crate::{
    connection::OpError,
    control,
    cursor::CursorFormat,
    errors, metadata, output,
    output::columnar::{self, ColumnarPlan, ColumnarTarget, RowCost as BatchCost, RowSlice},
    types::ColumnarApi,
    types::OutputTypes,
};
use pyo3::exceptions::{
    PyOverflowError, PyStopIteration, PyTypeError, PyUnicodeDecodeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::PyTuple;
use sqlaero_core::charset::output::OutputCodec;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::memory::{Buffer, MemoryError, Reservation};
use sqlaero_core::result::{
    decode::{Options, Plan},
    lifecycle::Lifecycle,
    text::{Buffered, Cell, Column, Columns, Header, RowBatch},
};
use sqlaero_core::transport::deadline::IoBudget;
use std::mem::size_of;
use std::sync::{Arc, Mutex, MutexGuard};

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
thread_local! {
    static LARGEST_BATCH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CREDIT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Bound aggregate field work without restarting a signal check at every row.
/// Row checkpoints and long-value decoder checkpoints remain independent.
#[derive(Default)]
struct FetchProgress {
    fields: usize,
    bytes: usize,
}
impl FetchProgress {
    fn field(&mut self, py: Python<'_>, bytes: usize, budget: Option<&IoBudget>) -> PyResult<()> {
        self.fields += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.fields == 64 || self.bytes >= 64 * 1024 {
            control::checkpoint(py, budget.map(|budget| budget as &dyn control::Checkpoint))?;
            self.fields = 0;
            self.bytes = 0;
        }
        Ok(())
    }
}

/// Build the decode plan from parsed column metadata and execute-time options.
pub(crate) fn column_plan(column: &Column, options: Options) -> Plan {
    Plan::new(
        column.type_code,
        column.flags,
        column.collation_id,
        column.column_length,
        options,
    )
    .with_decimals(column.decimals)
}

/// Freeze column decode policy under the native column owner's memory scope.
pub(crate) fn build_column_plans(
    py: Python<'_>,
    columns: &Columns,
    options: Options,
) -> Result<Buffer<Plan>, OpError> {
    let mut plans = Buffer::tracked(columns.scope());
    plans
        .reserve(columns.len())
        .map_err(|error| output::memory(py, error))?;
    for (index, column) in columns.iter().enumerate() {
        plans
            .push(column_plan(column, options))
            .map_err(|error| output::memory(py, error))?;
        if index.is_multiple_of(64) {
            py.check_signals().map_err(OpError::Signal)?;
        }
    }
    Ok(plans)
}

pub(crate) enum PrefixCredit {
    Batch(Reservation, usize),
    Single(Reservation),
    Pause(MemoryError),
    Impossible(MemoryError),
}

impl PrefixCredit {
    fn failed_single(error: MemoryError) -> Self {
        match error {
            MemoryError::Result { .. } => Self::Impossible(error),
            _ => Self::Pause(error),
        }
    }
}

struct ColumnarResult {
    live: columnar::LiveCharges,
    plan: ColumnarPlan,
    scope: Arc<sqlaero_core::memory::Scope>,
}
impl ColumnarResult {
    fn build(
        &self,
        py: Python<'_>,
        types: &OutputTypes,
        slices: &[RowSlice<'_>],
        control: Option<&dyn control::Checkpoint>,
    ) -> PyResult<columnar::ColumnarOutput> {
        let target = match types.columnar() {
            Some(ColumnarApi::Arrow(api)) => ColumnarTarget::Arrow(api),
            Some(ColumnarApi::Polars(api)) => ColumnarTarget::Polars(api),
            Some(ColumnarApi::Pandas(api)) => ColumnarTarget::Pandas(api),
            None => {
                return Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "Missing columnar execution snapshot",
                ));
            }
        };
        // Only unfinished streams need to distinguish a retained export
        // from a permanent single-row limit on the next receive attempt.
        if control.is_none() {
            return columnar::build_and_export(py, &self.plan, slices, target, &self.scope, None);
        }
        columnar::build_and_export_tracked(
            py,
            &self.plan,
            slices,
            target,
            &self.scope,
            control,
            Some(&self.live),
        )
    }
}

struct ReadData {
    rows: Buffered,
    plans: Buffer<Plan>,
    vector: bool,
    _owner: Reservation,
}
/// Fully prepared but unpublished result. All fallible native/Python output
/// preparation finishes before Cursor exposes this execution's new snapshot.
pub(crate) struct PreparedResult {
    columnar: Option<Arc<ColumnarResult>>,
    metadata: Arc<metadata::Snapshot>,
    data: Option<Arc<ReadData>>,
    total: usize,
}
impl BatchCost {
    fn include(&mut self, other: Self) {
        self.credit = self.credit.max(other.credit);
        self.wire_bytes = self.wire_bytes.max(other.wire_bytes);
        self.staging = self.staging.max(other.staging);
    }
}

// Snapshot builds keys lazily. Keep the codec until a second receive is
// requested, then reuse the bound for this immutable set only.
enum DictKeys {
    Cold(OutputCodec),
    Estimated(usize),
    Ready,
}

// Snapshot's open-addressed caches grow at 75% occupancy. The old table
// remains charged while its replacement is populated.
fn cache_peak(entries: usize) -> Option<usize> {
    if entries == 0 {
        return Some(0);
    }
    let mut slots = 8usize;
    while entries > slots / 4 * 3 {
        slots = slots.checked_mul(2)?;
    }
    let old = if slots == 8 { 0 } else { slots / 2 };
    slots
        .checked_add(old)?
        .checked_mul(size_of::<Option<(usize, Py<PyAny>)>>())
}

fn dict_workspace(columns: &Columns, codec: OutputCodec) -> Option<usize> {
    use sqlaero_core::result::{keys::Name, text::Label};

    let count = columns.len();
    let slots = count.max(8);
    let mut labels = 0usize;
    let mut decoded = 0usize;
    let mut scratch = 0usize;
    let mut candidates = 0usize;
    let mut replaced = 0usize;
    // At most count distinct suffixes can be occupied or assigned for a base.
    let suffix = count.max(1).ilog10() as usize + 2;
    for index in 0..count {
        let mut width = 0usize;
        for label in [Label::Name, Label::Table, Label::Database] {
            let raw = columns.label(index, label)?;
            let borrowed = raw.is_empty()
                || match codec {
                    OutputCodec::Utf8(_) => std::str::from_utf8(raw).is_ok(),
                    OutputCodec::Ascii(_) | OutputCodec::ByteValues(_) | OutputCodec::Utf8mb3 => {
                        raw.is_ascii()
                    }
                    _ => false,
                };
            let length = if borrowed {
                raw.len()
            } else {
                // One point per input byte, including surrogate escapes. Both
                // point and WTF-8 buffers may double with the old buffer live.
                let length = raw.len().checked_mul(4)?;
                let bytes = length.checked_mul(2)?.max(8);
                let points = raw
                    .len()
                    .checked_mul(2)?
                    .max(8)
                    .checked_mul(size_of::<u32>())?;
                scratch = scratch.max(points.checked_add(points.max(bytes) / 2)?);
                labels = labels.checked_add(1)?;
                let owner = size_of::<Buffer<u8>>()
                    + size_of::<Option<Reservation>>()
                    + 2 * size_of::<usize>();
                decoded = decoded.checked_add(owner)?.checked_add(bytes)?;
                length
            };
            match label {
                Label::Name => width = length,
                Label::Table if count > 1 && length != 0 => {
                    width = width.checked_add(length)?.checked_add(1)?;
                }
                _ => (),
            }
        }
        // A single label is appended once. Otherwise allow qualification,
        // numbering and one simultaneous replacement without sorting labels.
        let capacity = if count == 1 {
            if width == 0 { 0 } else { width.max(8) }
        } else {
            let final_len = width.checked_add(suffix)?;
            replaced = replaced.max(final_len);
            final_len.checked_mul(2)?.max(8)
        };
        candidates = candidates.checked_add(capacity)?;
    }
    // KeyLabels has three borrowed-or-Arc views, bounded by Name's three
    // slices. A private Rule has two indexes and two flags (one padded word).
    let word = size_of::<usize>();
    let views = slots.checked_mul(size_of::<Name<'_>>())?;
    let retained = slots
        .checked_mul(word + size_of::<Buffer<u8>>())?
        .checked_add(candidates)?;
    let label_storage = decoded.checked_add(cache_peak(labels)?)?;
    let decoding = views.checked_add(scratch)?;
    let building = retained
        .checked_add(views.checked_mul(2)?)?
        .checked_add(slots.checked_mul(4 * word)?)?
        .checked_add(replaced)?;
    let publishing = retained.checked_add(cache_peak(count)?)?;
    label_storage.checked_add(decoding.max(building).max(publishing))
}

/// Columnar cursors track independent delivery and framing maxima.
enum StreamLayout {
    Rows {
        plans: Buffer<Plan>,
        keys: DictKeys,
        next: Option<(usize, Option<Reservation>)>,
    },
    Columnar {
        measured: Buffer<BatchCost>,
        peak: BatchCost,
        suffix_end: usize,
        tail: BatchCost,
    },
}
// Only an unfinished result needs to observe external charges. Reuse the
// confirmed count's slot so the queue keeps its existing admission cost.
enum StreamProgress {
    Receiving(Option<columnar::LiveCharges>),
    Complete(usize),
}

/// One immutable layout and received native batches, without transport or a
/// manufactured completion. Full consumed batches release their actual storage;
/// a partially consumed batch keeps only its necessary bounded owner alive.
pub(crate) struct StreamRows {
    columns: Arc<sqlaero_core::result::text::Columns>,
    encoding: sqlaero_core::result::value::RowEncoding,
    layout: StreamLayout,
    vector: bool,
    pub(crate) deferred_pause: bool,
    batches: Buffer<Option<RowBatch>>,
    head: usize,
    front: usize,
    available: usize,
    position: usize,
    progress: StreamProgress,
    _owner: Reservation,
}
impl StreamRows {
    #[cfg(test)]
    fn new(py: Python<'_>, header: Header, options: Options) -> Result<Self, OpError> {
        Self::prepare(py, header, options, false)
    }
    fn prepare(
        py: Python<'_>,
        header: Header,
        options: Options,
        columnar: bool,
    ) -> Result<Self, OpError> {
        let scope = header.columns.scope();
        let owner = scope
            .charge(size_of::<Self>())
            .map_err(|error| output::memory(py, error))?;
        let layout = if columnar {
            StreamLayout::Columnar {
                measured: Buffer::tracked(scope),
                peak: BatchCost::default(),
                suffix_end: 0,
                tail: BatchCost::default(),
            }
        } else {
            StreamLayout::Rows {
                plans: build_column_plans(py, &header.columns, options)?,
                keys: DictKeys::Ready,
                next: None,
            }
        };
        Ok(Self {
            batches: Buffer::tracked(scope),
            deferred_pause: false,
            layout,
            vector: options.decode_vector,
            columns: header.columns,
            encoding: header.encoding,
            head: 0,
            front: 0,
            available: 0,
            position: 0,
            progress: StreamProgress::Receiving(None),
            _owner: owner,
        })
    }
    pub(crate) fn has_live_charges(&self) -> bool {
        matches!(&self.progress, StreamProgress::Receiving(Some(live)) if live.live_count() > 0)
    }

    pub(crate) fn row_credit(
        &mut self,
        limit: usize,
        compressed: bool,
    ) -> Result<(usize, Option<Reservation>), MemoryError> {
        let StreamLayout::Rows { keys, .. } = &mut self.layout else {
            return Ok((limit, None));
        };
        let bytes = match *keys {
            DictKeys::Ready => return Ok((limit, None)),
            _ if self.available == 0 => return Ok((1, None)),
            DictKeys::Cold(codec) => {
                let bytes = dict_workspace(&self.columns, codec).unwrap_or(usize::MAX);
                *keys = DictKeys::Estimated(bytes);
                bytes
            }
            DictKeys::Estimated(bytes) => bytes,
        };
        let scope = self.columns.scope();
        let guard = scope.charge(bytes)?;
        // A short end packet and its owned completion coexist. Probe, but
        // do not withhold, their space and any queue replacement or codec work.
        let growth = if self.head == 0 && self.batches.len() == self.batches.capacity() {
            self.batches
                .capacity()
                .saturating_mul(2)
                .max(8)
                .saturating_mul(size_of::<Option<RowBatch>>())
        } else {
            0
        };
        let control = size_of::<sqlaero_core::result::text::Completion>() + 8;
        let compression = if compressed { 2 * 16 * 1024 } else { 0 };
        let headroom = growth.saturating_add(control + compression);
        drop(scope.charge(headroom)?);
        // Keep small rows batched even under tight quotas. The first row
        // owns its own page, so its payload and cell widths give a scale
        // for a normal parser window. This probe never admits a real row.
        const WINDOW: usize = 256 * 1024;
        let mut batch = limit;
        if limit > 1 && scope.charge(headroom.saturating_add(WINDOW)).is_err() {
            let width = self
                .batches
                .get(self.head)
                .and_then(Option::as_ref)
                .and_then(|batch| batch.row(self.front))
                .map_or(WINDOW, |row| {
                    row.bytes.len().saturating_add(size_of_val(row.fields))
                });
            batch = limit.min((WINDOW / width.max(1)).max(1));
            while batch > 1 {
                let projected = batch.saturating_mul(width).saturating_mul(2);
                if scope.charge(headroom.saturating_add(projected)).is_ok() {
                    break;
                }
                batch /= 2;
            }
        }
        Ok((batch, Some(guard)))
    }

    // The synchronous fetch driver pairs reserve with exactly one advance.
    pub(crate) fn reserve_fetch(&mut self, compressed: bool) -> Result<(), MemoryError> {
        let plan = self.row_credit(usize::MAX, compressed)?;
        self.reserve_batch()?;
        if let StreamLayout::Rows {
            next,
            keys: DictKeys::Cold(_) | DictKeys::Estimated(_),
            ..
        } = &mut self.layout
        {
            *next = Some(plan);
        }
        Ok(())
    }

    pub(crate) fn take_fetch(&mut self) -> Option<(usize, Option<Reservation>)> {
        match &mut self.layout {
            StreamLayout::Rows { next, .. } => next.take(),
            StreamLayout::Columnar { .. } => None,
        }
    }

    /// Reserve before advancing the network parser. Compaction moves existing
    /// owners in place, so a subsequent push needs no allocation.
    pub(crate) fn reserve_batch(&mut self) -> Result<(), MemoryError> {
        if self.batches.len() == self.batches.capacity() && self.head != 0 {
            let retained = self.batches.len() - self.head;
            self.batches.as_mut_slice().rotate_left(self.head);
            self.batches.truncate(retained);
            if let StreamLayout::Columnar {
                measured,
                suffix_end,
                ..
            } = &mut self.layout
            {
                let consumed = self.head.min(measured.len());
                *suffix_end = suffix_end.saturating_sub(consumed);
                measured.as_mut_slice().rotate_left(consumed);
                measured.truncate(measured.len() - consumed);
            }
            self.head = 0;
        }
        if let StreamLayout::Columnar { measured, .. } = &mut self.layout {
            measured.reserve(self.batches.len() - measured.len() + 1)?;
        }
        self.batches.reserve(1)
    }
    pub(crate) fn push(&mut self, rows: RowBatch) -> Result<(), MemoryError> {
        let available = self
            .available
            .checked_add(rows.row_count)
            .filter(|count| self.position.checked_add(*count).is_some())
            .ok_or(MemoryError::Result {
                required: usize::MAX,
                limit: usize::MAX,
            })?;
        if rows.row_count != 0 {
            #[cfg(test)]
            LARGEST_BATCH.set(LARGEST_BATCH.get().max(rows.row_count));
            self.batches.push(Some(rows))?;
            self.available = available;
        }
        Ok(())
    }
    fn slices(&self, py: Python<'_>, count: usize) -> PyResult<Buffer<RowSlice<'_>>> {
        let mut slices = Buffer::tracked(self.columns.scope());
        slices
            .reserve_exact(count.min(self.batches.len() - self.head))
            .map_err(|e| output::memory(py, e))?;
        let mut remaining = count;
        let mut front = self.front;
        for batch in self.batches.iter().skip(self.head).flatten() {
            if remaining == 0 {
                break;
            }
            let take = remaining.min(batch.row_count - front);
            slices
                .push(RowSlice {
                    batch,
                    range: front..front + take,
                    first_row: self.position + (count - remaining),
                })
                .map_err(|e| output::memory(py, e))?;
            remaining -= take;
            front = 0;
        }
        Ok(slices)
    }
    pub(crate) fn available(&self) -> usize {
        self.available
    }
    pub(crate) fn position(&self) -> usize {
        self.position
    }
    /// Advance only rows actually consumed outside the cache, before a set
    /// terminator has been applied. Cached rows must be consumed first.
    pub(crate) fn advance_unbuffered(&mut self, py: Python<'_>, count: usize) -> PyResult<()> {
        if count == 0 {
            return Ok(());
        }
        self.position = self
            .position
            .checked_add(count)
            .filter(|_| self.available == 0 && !self.is_complete())
            .ok_or_else(|| errors::internal_state(py, "Invalid unbuffered stream position"))?;
        Ok(())
    }

    /// The outer protocol owner passes only an actually confirmed row total.
    pub(crate) fn finish(&mut self, total: usize) {
        self.progress = StreamProgress::Complete(total);
        if self.available == 0 {
            self.release_queue();
        }
    }
    pub(crate) fn is_complete(&self) -> bool {
        matches!(self.progress, StreamProgress::Complete(_))
    }
    /// Discard only actually received rows; it never fabricates an EOF.
    pub(crate) fn discard(&mut self) {
        self.deferred_pause = false;
        self.skip(self.available);
    }
    pub(crate) fn skip(&mut self, count: usize) -> usize {
        let skipped = count.min(self.available);
        let mut remaining = skipped;
        while remaining != 0 {
            let Some(rows) = self.batches[self.head].as_ref() else {
                self.head += 1;
                continue;
            };
            let take = remaining.min(rows.row_count - self.front);
            self.front += take;
            remaining -= take;
            if self.front == rows.row_count {
                if let StreamLayout::Columnar { measured, peak, .. } = &mut self.layout
                    && let Some(cost) = measured.get(self.head)
                {
                    if cost.credit == peak.credit {
                        peak.credit = 0;
                    }
                    if cost.wire_bytes == peak.wire_bytes || cost.staging == peak.staging {
                        peak.wire_bytes = 0;
                    }
                }
                drop(self.batches.as_mut_slice()[self.head].take());
                self.head += 1;
                self.front = 0;
            }
        }
        self.available -= skipped;
        self.position += skipped;
        if self.available == 0 {
            self.release_queue();
        }
        skipped
    }
    fn release_queue(&mut self) {
        if let StreamLayout::Columnar {
            measured,
            peak,
            suffix_end,
            tail,
        } = &mut self.layout
        {
            *suffix_end = 0;
            *tail = BatchCost::default();
            *measured = Buffer::tracked(self.columns.scope());
            *peak = BatchCost::default();
        }
        self.batches = Buffer::tracked(self.columns.scope());
        self.head = 0;
        self.front = 0;
    }
}

/// A borrowed view lets buffered and streaming sources share exactly one field
/// decoder. Buffered callers provide constant base zero and keep their existing
/// DIRECT/DICT/BINARY specialization and ownership graph.
struct RowSource<'a> {
    hint: std::cell::Cell<usize>,
    rows: &'a RowBatch,
    plans: &'a [Plan],
    budget: Option<&'a IoBudget>,
}
struct State {
    page_hint: usize,
    columnar: Option<Arc<ColumnarResult>>,
    snapshot: Option<Py<OutputTypes>>,
    data: Option<Arc<ReadData>>,
    metadata: Option<Arc<metadata::Snapshot>>,
    columns: Option<Py<metadata::Columns>>,
    position: usize,
    total: usize,
    arraysize: usize,
    abandoned: bool,
}

impl State {
    fn update_stream_position(&mut self, rows: &StreamRows) {
        self.page_hint = 0;
        self.position = rows.position;
        if let StreamProgress::Complete(total) = rows.progress {
            self.total = total;
        }
    }
}

/// A concrete per-Cursor operation owner. It never owns the connection wire.
pub(crate) struct Operation<'a>(&'a Reader);
#[cfg(feature = "internal-probes")]
pub(crate) struct OwnedOperation(Py<Reader>);

#[cfg(feature = "internal-probes")]
impl Drop for OwnedOperation {
    fn drop(&mut self) {
        self.0.get().finish_operation();
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        self.0.finish_operation();
    }
}

// Expand the checked converter in each row strategy so its captures stay local.
macro_rules! row_decoder {
    ($reader:ident, $py:ident, $data:ident, $fields:ident, $types:ident, $row_index:ident, $start:ident, $progress:ident, $budget:ident) => {
        |column_index: usize, cell: &Cell, plan: Plan| -> PyResult<Bound<'py, PyAny>> {
            let source = cell
                .get($fields.bytes)
                .map_err(|error| errors::wire($py, error))?;
            let bytes = source.map_or(0, <[u8]>::len);
            let value = match source {
                None => $py.None().into_bound($py),
                Some(value) => {
                    let decoded = if BINARY {
                        let column = $data.rows.columns.get(column_index).ok_or_else(|| {
                            errors::client(
                                $py,
                                ClientErrorCode::InternalState,
                                "binary result column is unavailable",
                            )
                        })?;
                        sqlaero_core::protocol::binary::value(column, value)
                            .map_err(|error| errors::wire($py, error))
                            .and_then(|value| {
                                output::value_checked(
                                    $py,
                                    value,
                                    plan,
                                    $types,
                                    Some($data.rows.scope()),
                                    $budget,
                                )
                            })
                    } else {
                        output::field_checked(
                            $py,
                            value,
                            plan,
                            $types,
                            Some($data.rows.scope()),
                            $budget,
                        )
                    };
                    match decoded {
                        Ok(value) => value,
                        Err(error) => {
                            Self::annotate_decode_error(
                                $reader,
                                $py,
                                &error,
                                value,
                                $row_index,
                                column_index,
                                $start,
                            );
                            return Err(error);
                        }
                    }
                }
            };
            $progress.field($py, bytes, $data.budget)?;
            Ok(value)
        }
    };
}

impl Reader {
    pub(crate) fn finish_operation(&self) {
        // Retirement never frees an active fetch's owned Arc. Clear only the
        // Reader's retained rows after that operation reaches its safe exit.
        if self.lifecycle.finish() {
            self.release_retired_rows();
        }
    }
}

/// The production Rust read component. Cursor embeds this ordinary Rust value;
/// its private Python exposure only permits direct contract checks and adds no
/// extra Python object or dispatch layer to production Cursor calls.
#[pyclass(frozen, name = "_Rows", module = "sqlaero._sqlaero")]
pub(crate) struct Reader {
    state: Mutex<State>,
    lifecycle: Lifecycle,
    types: Py<OutputTypes>,
    pub(crate) format: CursorFormat,
}
#[cfg(test)]
impl From<bool> for CursorFormat {
    fn from(dictionary: bool) -> Self {
        if dictionary { Self::Dict } else { Self::Tuple }
    }
}
impl Reader {
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.types)?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(snapshot) = &state.snapshot {
            visit.call(snapshot)?;
        }
        Ok(())
    }
    pub(crate) fn clear_snapshot(&self) {
        let old = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .take();
        drop(old);
    }
    pub(crate) fn set_snapshot(
        &self,
        py: Python<'_>,
        snapshot: Option<Py<OutputTypes>>,
    ) -> PyResult<()> {
        let old = std::mem::replace(&mut self.lock(py)?.snapshot, snapshot);
        drop(old);
        Ok(())
    }
    pub(crate) fn snapshot(&self, py: Python<'_>) -> PyResult<Py<OutputTypes>> {
        Ok(self
            .lock(py)?
            .snapshot
            .as_ref()
            .unwrap_or(&self.types)
            .clone_ref(py))
    }
    fn validate_output(
        &self,
        py: Python<'_>,
        output: &columnar::ColumnarOutput,
        count: usize,
    ) -> PyResult<()> {
        let valid = self
            .lock(py)?
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.get().columnar())
            .is_some_and(|api| output.has_class(py, api.result_class()));
        if !valid || output.row_count != count {
            return Err(errors::internal_state(
                py,
                "Unexpected columnar result type or row count",
            ));
        }
        Ok(())
    }
    fn freeze(
        &self,
        py: Python<'_>,
        metadata: &metadata::Snapshot,
        columns: &Columns,
        options: Options,
    ) -> Result<Option<Arc<ColumnarResult>>, OpError> {
        let Some(target) = self.format.provider() else {
            return Ok(None);
        };
        Ok(Some(Arc::new(ColumnarResult {
            plan: ColumnarPlan::for_delivery(py, metadata, columns, options, target)?,
            live: columnar::LiveCharges::new(),
            scope: Arc::clone(columns.scope()),
        })))
    }
    /// Size one possible next fetch, including real nested slots. The
    /// batch owner cannot be released until its last row has been read.
    fn row_credit(
        py: Python<'_>,
        layout: &ColumnarResult,
        batch: &RowBatch,
        index: usize,
        budget: &IoBudget,
    ) -> PyResult<BatchCost> {
        #[cfg(test)]
        CREDIT_SCANS.set(CREDIT_SCANS.get() + 1);
        columnar::estimate_row_cost(py, &layout.plan, batch, index, budget)
    }

    /// Build the replacement queue and payload before committing either.
    fn compact_tail(
        py: Python<'_>,
        layout: &ColumnarResult,
        rows: &mut StreamRows,
        budget: &IoBudget,
    ) -> PyResult<(BatchCost, Result<(), MemoryError>)> {
        let batch = rows
            .batches
            .get(rows.head)
            .and_then(Option::as_ref)
            .ok_or_else(|| errors::internal_state(py, "Missing streaming tail batch"))?;
        let cost = Self::row_credit(py, layout, batch, rows.front, budget)?;
        let row = batch
            .row(rows.front)
            .ok_or_else(|| errors::internal_state(py, "Missing streaming tail row"))?;
        let mut batches = Buffer::tracked(batch.scope());
        let mut measured = Buffer::tracked(batch.scope());
        if let Err(error) = batches
            .reserve_exact(1)
            .and_then(|()| batches.push(None))
            .and_then(|()| measured.reserve_exact(1))
            .and_then(|()| measured.push(cost))
        {
            return Ok((cost, Err(error)));
        }

        // A dedicated page already owns exactly one wire row. It can move
        // with the batch without a second copy of a potentially large value.
        let compact = if batch.tail_shares_page() {
            let mut length = 0usize;
            for cell in row.fields {
                if let Some(value) = cell.get(row.bytes).map_err(|e| errors::wire(py, e))? {
                    length = length.saturating_add(value.len());
                }
            }
            let mut bytes = Buffer::tracked(batch.scope());
            let mut fields = Buffer::tracked(batch.scope());
            if let Err(error) = fields
                .reserve_exact(row.len())
                .and_then(|()| bytes.reserve_exact(length))
            {
                return Ok((cost, Err(error)));
            }
            let mut progress = FetchProgress::default();
            for cell in row.fields {
                progress.field(py, 0, Some(budget))?;
                let raw = cell.get(row.bytes).map_err(|e| errors::wire(py, e))?;
                let field = if let Some(value) = raw {
                    let start = bytes.len();
                    for chunk in value.chunks(64 * 1024) {
                        progress.field(py, chunk.len(), Some(budget))?;
                        bytes
                            .extend_from_slice(chunk)
                            .map_err(|e| output::memory(py, e))?;
                    }
                    Cell::range(start, bytes.len()).map_err(|e| errors::wire(py, e))?
                } else {
                    Cell::null()
                };
                fields.push(field).map_err(|e| output::memory(py, e))?;
            }
            Some((fields, bytes))
        } else {
            None
        };
        let slot = &mut rows.batches.as_mut_slice()[rows.head];
        let batch = slot
            .as_mut()
            .ok_or_else(|| errors::internal_state(py, "Missing streaming tail batch"))?;
        if let Err(error) = batch.retain_tail(compact) {
            return match error {
                sqlaero_core::result::text::ResultError::Memory(error) => Ok((cost, Err(error))),
                sqlaero_core::result::text::ResultError::Wire(error) => {
                    Err(errors::wire(py, error))
                }
                _ => Err(errors::internal_state(
                    py,
                    "Unexpected streaming tail failure",
                )),
            };
        }
        batches.as_mut_slice()[0] = slot.take();
        rows.batches = batches;
        rows.head = 0;
        rows.front = 0;
        rows.layout = StreamLayout::Columnar {
            measured,
            peak: cost,
            suffix_end: 1,
            tail: BatchCost::default(),
        };
        Ok((cost, Ok(())))
    }

    /// A partial batch keeps its original maximum until its storage is
    /// released. Only newly queued batches need a field scan. An interrupt
    /// leaves the unfinished batch unmeasured and its native rows intact.
    pub(crate) fn prefix_credit(
        &self,
        py: Python<'_>,
        rows: &mut StreamRows,
        budget: &IoBudget,
        remaining: usize,
        compressed: bool,
    ) -> PyResult<PrefixCredit> {
        if remaining != 0 && rows.deferred_pause {
            // There is no incoming batch. Keep the ordinary advance path
            // without reserving output storage or scanning cached fields.
            let empty = rows
                .columns
                .scope()
                .charge(0)
                .map_err(|e| output::memory(py, e))?;
            return Ok(PrefixCredit::Single(empty));
        }
        let layout = self.layout(py)?;
        let StreamLayout::Columnar {
            measured,
            peak,
            suffix_end,
            tail,
        } = &mut rows.layout
        else {
            return Err(errors::internal_state(
                py,
                "Columnar prefix requires a columnar layout",
            ));
        };
        if peak.credit == 0 || peak.wire_bytes == 0 {
            // Convert the pending tail to suffix maxima only after the
            // previous suffix has drained. Each cost is folded at most
            // once, even when equal maxima leave one batch at a time.
            if rows.head >= *suffix_end {
                let mut suffix = BatchCost::default();
                for cost in measured.as_mut_slice().iter_mut().skip(rows.head).rev() {
                    suffix.include(*cost);
                    *cost = suffix;
                }
                *suffix_end = measured.len();
                *tail = BatchCost::default();
            }
            *peak = *tail;
            if let Some(&suffix) = measured.get(rows.head) {
                peak.include(suffix);
            }
        }
        for (slot, entry) in rows.batches.iter().enumerate().skip(measured.len()) {
            let mut cost = BatchCost::default();
            if let Some(batch) = entry {
                let first = if slot == rows.head { rows.front } else { 0 };
                for index in first..batch.row_count {
                    cost.include(Self::row_credit(py, &layout, batch, index, budget)?);
                }
            }
            measured.push(cost).map_err(|e| output::memory(py, e))?;
            tail.include(cost);
            peak.include(cost);
        }
        let mut cost = *peak;
        let guard = match layout.scope.charge(cost.credit) {
            Ok(guard) => guard,
            Err(MemoryError::Result { .. })
                if rows.available == 1 && !rows.is_complete() && layout.live.live_count() == 0 =>
            {
                // A replacement can exceed the result limit even when delivery
                // fits. Retry the exact tail charge against the last valid state.
                cost = match Self::compact_tail(py, &layout, rows, budget)? {
                    (tail, Ok(()) | Err(MemoryError::Result { .. })) => tail,
                    (_, Err(error)) => return Ok(PrefixCredit::Pause(error)),
                };
                match layout.scope.charge(cost.credit) {
                    Ok(guard) => guard,
                    Err(error) => return Ok(PrefixCredit::failed_single(error)),
                }
            }
            Err(error) => return Ok(PrefixCredit::Pause(error)),
        };
        if remaining == 0 {
            return Ok(PrefixCredit::Single(guard));
        }
        let compression_work = if compressed { 2 * 16 * 1024 } else { 0 };
        let growth = if rows.head == 0 && rows.batches.len() == rows.batches.capacity() {
            rows.batches
                .capacity()
                .saturating_mul(2)
                .max(8)
                .saturating_mul(size_of::<Option<RowBatch>>() + size_of::<BatchCost>())
        } else {
            0
        };
        let staging = cost
            .staging
            .saturating_add(compression_work)
            .saturating_add(size_of::<RowBatch>());
        let headroom = growth.saturating_add(staging.max(8 * size_of::<Option<RowBatch>>()));
        if let Err(error) = layout.scope.charge(headroom) {
            return Ok(PrefixCredit::Pause(error));
        }
        // Query::advance_inner yields after 256 KiB of payload. Size a
        // normal window for raw growth, conversion (up to four UTF-8
        // bytes per source byte) and field storage. This is a probe only:
        // framing charges the actual message, independently of its cap.
        const WINDOW: usize = 256 * 1024;
        if remaining > 1 && cost.wire_bytes < WINDOW {
            let mut count = remaining.min(WINDOW);
            // Three windows for overlapping old and new raw buffers,
            // plus up to four for expansion into UTF-8.
            let window = WINDOW * (3 + 4);
            while count > 1 {
                let fields = count
                    .saturating_mul(rows.columns.len())
                    .saturating_mul(size_of::<Cell>())
                    .saturating_mul(3);
                if layout
                    .scope
                    .charge(window.saturating_add(fields).max(headroom))
                    .is_ok()
                {
                    return Ok(PrefixCredit::Batch(guard, count));
                }
                count /= 2;
            }
        }
        Ok(PrefixCredit::Single(guard))
    }
    fn layout(&self, py: Python<'_>) -> PyResult<Arc<ColumnarResult>> {
        let layout = self.lock(py)?.columnar.clone();
        layout.ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "Missing frozen columnar layout",
            )
        })
    }
}
impl Reader {
    /// Decode one confirmed output row directly into a private integer-keyed
    /// dict using the ordinary field loop and the confirmed output's own keys.
    /// A failed mapping can retry from the original immutable native snapshot.
    pub(crate) fn snapshot_dict<'py>(
        py: Python<'py>,
        rows: &RowBatch,
        plans: &[Plan],
        types: &Py<OutputTypes>,
        keys: &Bound<'py, PyTuple>,
    ) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        if !rows.has_single_row(plans.len()) || keys.len() != plans.len() {
            return Err(errors::client(
                py,
                ClientErrorCode::InternalState,
                "A confirmed CALL output snapshot requires one row and matching field plans and position keys",
            ));
        }
        let source = RowSource {
            hint: std::cell::Cell::new(0),
            rows,
            plans,
            budget: None,
        };
        let types = types.borrow(py);
        let mut progress = FetchProgress::default();
        let fields = rows
            .row(0)
            .ok_or_else(|| errors::internal_state(py, "missing CALL output row"))?;
        let output = match rows.encoding {
            sqlaero_core::result::value::RowEncoding::Binary => {
                Self::row_tuple::<true, true, true>(
                    None,
                    py,
                    &source,
                    fields,
                    &types,
                    0,
                    0,
                    &mut progress,
                    Some(keys),
                )?
            }
            sqlaero_core::result::value::RowEncoding::Text => Self::row_tuple::<true, true, false>(
                None,
                py,
                &source,
                fields,
                &types,
                0,
                0,
                &mut progress,
                Some(keys),
            )?,
        };
        output
            .cast_into::<pyo3::types::PyDict>()
            .map_err(Into::into)
    }

    /// Share the stored integer fetch count boundary with SS callers.
    pub(crate) fn fetch_size(
        &self,
        py: Python<'_>,
        size: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<usize> {
        let size = match size {
            None => self.lock(py)?.arraysize,
            Some(size) if size.is_none() => self.lock(py)?.arraysize,
            Some(size) => {
                let size = crate::config::nonneg_int(size, "fetchmany size")?;
                match size.extract::<usize>() {
                    Ok(value) => value,
                    Err(error) if error.is_instance_of::<PyOverflowError>(py) => usize::MAX,
                    Err(error) => return Err(error),
                }
            }
        };
        Ok(size)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.lifecycle.is_retired()
    }
    pub(crate) fn empty(types: Py<OutputTypes>) -> Self {
        Self::with_format(types, CursorFormat::Tuple)
    }
    pub(crate) fn with_format(types: Py<OutputTypes>, format: impl Into<CursorFormat>) -> Self {
        let format = format.into();
        Self {
            state: Mutex::new(State {
                page_hint: 0,
                columnar: None,
                snapshot: None,
                data: None,
                metadata: None,
                columns: None,
                position: 0,
                total: 0,
                arraysize: format.arraysize(),
                abandoned: false,
            }),
            lifecycle: Lifecycle::default(),
            types,
            format,
        }
    }
    pub(crate) fn operation(&self, py: Python<'_>) -> PyResult<Operation<'_>> {
        self.begin_operation(py)?;
        Ok(Operation(self))
    }

    #[cfg(feature = "internal-probes")]
    pub(crate) fn owned_operation(owner: Py<Self>, py: Python<'_>) -> PyResult<OwnedOperation> {
        owner.get().begin_operation(py)?;
        Ok(OwnedOperation(owner))
    }

    pub(crate) fn begin_operation(&self, py: Python<'_>) -> PyResult<()> {
        if !self.lifecycle.try_begin() {
            return Err(errors::client(
                py,
                ClientErrorCode::InterfaceBusy,
                "Cursor is busy executing or reading another operation",
            ));
        }
        Ok(())
    }
    fn release_retired_rows(&self) {
        let released = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (state.data.take(), state.columnar.take())
        };
        drop(released);
    }
    /// Mandatory context cleanup can retire a busy Cursor without cancelling
    /// its current local operation or destroying metadata and saved counters.
    pub(crate) fn retire(&self) {
        if self.lifecycle.retire() {
            self.release_retired_rows();
        }
    }
    fn lock(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, State>> {
        match self.state.lock() {
            Ok(state) => Ok(state),
            Err(error) => {
                let _ = self.lifecycle.retire();
                error.into_inner().data.take();
                Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "Cursor was retired after a native state failure",
                ))
            }
        }
    }
    pub(crate) fn open(&self, py: Python<'_>) -> PyResult<()> {
        if self.lifecycle.is_retired() {
            Err(Self::closed_error(py))
        } else {
            Ok(())
        }
    }

    pub(crate) fn closed_error(py: Python<'_>) -> PyErr {
        errors::client(
            py,
            ClientErrorCode::SessionState,
            "Cursor is closed or permanently retired",
        )
    }

    /// Navigation checks retirement together with its actual position. Build
    /// any Python error only after releasing the mutex. An already active
    /// fetch retains its separate, intentionally permitted completion policy.
    fn navigation_state(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, State>> {
        let state = self.lock(py)?;
        if self.lifecycle.is_retired() {
            drop(state);
            return Err(Self::closed_error(py));
        }
        Ok(state)
    }
    /// Install only a fully consumed, resource-valid final result. The outer
    /// executor owns this Reader's operation guard for the entire user call.
    pub(crate) fn install(
        &self,
        py: Python<'_>,
        rows: Buffered,
        options: Options,
        codec: OutputCodec,
    ) -> Result<(), OpError> {
        self.publish(py, self.prepare(py, rows, options, codec)?)
            .map_err(Into::into)
    }
    pub(crate) fn prepare(
        &self,
        py: Python<'_>,
        rows: Buffered,
        options: Options,
        codec: OutputCodec,
    ) -> Result<PreparedResult, OpError> {
        let metadata = metadata::Snapshot::new(
            py,
            Some(Arc::clone(&rows.columns)),
            codec,
            options.decode_text_strict,
        )?;
        let columnar = self.freeze(py, &metadata, &rows.columns, options)?;
        let total = rows.row_count;
        let data = if total == 0 {
            None
        } else {
            let owner = rows
                .scope()
                .charge(size_of::<ReadData>() + 2 * size_of::<usize>() - size_of::<Buffered>())
                .map_err(|error| output::memory(py, error))?;
            let plans = if columnar.is_some() {
                Buffer::new()
            } else {
                build_column_plans(py, &rows.columns, options)?
            };
            Some(Arc::new(ReadData {
                rows,
                plans,
                vector: options.decode_vector,
                _owner: owner,
            }))
        };
        Ok(PreparedResult {
            columnar,
            metadata,
            data,
            total,
        })
    }
    pub(crate) fn publish(&self, py: Python<'_>, prepared: PreparedResult) -> PyResult<()> {
        let PreparedResult {
            columnar,
            metadata,
            data,
            total,
        } = prepared;
        let old = {
            let mut state = self.lock(py)?;
            state.columnar = columnar;
            let old_metadata = state.metadata.replace(metadata);
            let old_columns = state.columns.take();
            state.position = 0;
            state.page_hint = 0;
            state.total = total;
            state.abandoned = false;
            (
                std::mem::replace(&mut state.data, data),
                old_metadata,
                old_columns,
            )
        };
        drop(old);
        Ok(())
    }
    /// Prepare a stream's layout once and publish only fully prepared metadata.
    /// The caller owns Reader.operation; this method never acquires it again.
    pub(crate) fn stream_header(
        &self,
        py: Python<'_>,
        header: Header,
        options: Options,
        codec: OutputCodec,
    ) -> Result<StreamRows, OpError> {
        let metadata = metadata::Snapshot::new(
            py,
            Some(Arc::clone(&header.columns)),
            codec,
            options.decode_text_strict,
        )?;
        let mut rows = StreamRows::prepare(py, header, options, self.format.provider().is_some())?;
        if self.format == CursorFormat::Dict
            && let StreamLayout::Rows { keys, .. } = &mut rows.layout
        {
            *keys = DictKeys::Cold(codec);
        }
        let columnar = self.freeze(py, &metadata, &rows.columns, options)?;
        if let Some(layout) = &columnar {
            rows.progress = StreamProgress::Receiving(Some(layout.live.clone()));
        }
        self.publish(
            py,
            PreparedResult {
                columnar,
                metadata,
                data: None,
                total: 0,
            },
        )?;
        Ok(rows)
    }

    fn stream_materialize<'py, const DIRECT: bool, const DICT: bool, const BINARY: bool>(
        &self,
        py: Python<'py>,
        cache: &StreamRows,
        count: usize,
        one: bool,
        keys: Option<&Bound<'py, PyTuple>>,
        budget: Option<&IoBudget>,
    ) -> PyResult<(Bound<'py, PyAny>, usize)> {
        let snapshot;
        let types = if cache.vector {
            snapshot = self.snapshot(py)?;
            snapshot.borrow(py)
        } else {
            self.types.borrow(py)
        };
        let StreamLayout::Rows { plans, .. } = &cache.layout else {
            return Err(errors::internal_state(
                py,
                "Missing streaming row decoder plans",
            ));
        };
        let start = cache.position;
        let mut progress = FetchProgress::default();
        let mut index = start;
        let mut sources = cache
            .batches
            .iter()
            .skip(cache.head)
            .filter_map(Option::as_ref);
        let mut front = cache.front;
        let hint = if front == 0 {
            0
        } else {
            self.lock(py)?.page_hint
        };
        let mut source = sources.next().map(|rows| RowSource {
            hint: std::cell::Cell::new(hint),
            rows,
            plans,
            budget,
        });
        let mut page = sqlaero_core::result::text::PageRows::default();
        let mut next = |scratch: Option<&mut Vec<Py<PyAny>>>| -> PyResult<Bound<'py, PyAny>> {
            let Some(current) = &source else {
                return Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "stream row owner is unavailable",
                ));
            };
            let fields = if let Some(row) = page.next() {
                row
            } else {
                let mut hint = current.hint.get();
                page = current.rows.page_rows(front, &mut hint).ok_or_else(|| {
                    errors::internal_state(py, "native row location is unavailable")
                })?;
                current.hint.set(hint);
                page.next()
                    .ok_or_else(|| errors::internal_state(py, "empty native page"))?
            };
            let row = if let Some(scratch) = scratch {
                self.wide_row_tuple::<BINARY>(
                    py,
                    current,
                    fields,
                    &types,
                    index,
                    start,
                    &mut progress,
                    scratch,
                )?
            } else {
                Self::row_tuple::<DIRECT, DICT, BINARY>(
                    Some(self),
                    py,
                    current,
                    fields,
                    &types,
                    index,
                    start,
                    &mut progress,
                    keys,
                )?
            };
            index += 1;
            front += 1;
            if front == current.rows.row_count {
                front = 0;
                source = sources.next().map(|rows| RowSource {
                    hint: std::cell::Cell::new(0),
                    rows,
                    plans,
                    budget,
                });
            }
            Ok(row)
        };
        let output = if DIRECT {
            if one {
                next(None)?
            } else {
                crate::py_util::tuple_from_values(py, (0..count).map(|_| next(None)))?.into_any()
            }
        } else {
            let mut scratch = Vec::new();
            if one {
                next(Some(&mut scratch))?
            } else {
                crate::py_util::tuple_from_values(py, (0..count).map(|_| next(Some(&mut scratch))))?
                    .into_any()
            }
        };
        Ok((output, source.map_or(0, |source| source.hint.get())))
    }

    /// Consume only cached rows. The outer owner receives enough rows first and
    /// supplies the original budget or a local budget for an already complete set.
    /// Output, final checks and native ownership publication form one commit.
    pub(crate) fn stream_read<'py>(
        &self,
        py: Python<'py>,
        rows: &mut StreamRows,
        count: Option<usize>,
        one: bool,
        budget: &IoBudget,
        validate: impl FnOnce() -> PyResult<()>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.open(py)?;
        let budget = (!rows.is_complete()).then_some(budget);
        control::checkpoint(py, budget.map(|budget| budget as &dyn control::Checkpoint))?;
        let count = count.unwrap_or(rows.available).min(rows.available);
        if self.format.provider().is_some() && (count != 0 || !one) {
            let layout = self.layout(py)?;
            let slices = rows.slices(py, count)?;
            let control = budget.map(|budget| budget as &dyn control::Checkpoint);
            let output = layout.build(py, self.snapshot(py)?.get(), slices.as_slice(), control)?;
            self.validate_output(py, &output, count)?;
            drop(slices);
            control::checkpoint(py, control)?;
            validate()?;
            {
                let mut state = self.navigation_state(py)?;
                rows.skip(count);
                state.update_stream_position(rows);
            }
            return Ok(output.into_committed(py));
        }
        let count = if one { count.min(1) } else { count };
        let (output, hint) = if count == 0 {
            let empty = if one {
                py.None().into_bound(py)
            } else {
                PyTuple::empty(py).into_any()
            };
            (empty, 0)
        } else {
            let keys = if self.format == CursorFormat::Dict {
                let metadata = self.lock(py)?.metadata.clone();
                let metadata = metadata.ok_or_else(|| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "stream dictionary metadata is unavailable",
                    )
                })?;
                let tuple = metadata.key_tuple(py)?;
                if let StreamLayout::Rows { keys, .. } = &mut rows.layout {
                    *keys = DictKeys::Ready;
                }
                Some(tuple)
            } else {
                None
            };
            match (
                rows.encoding,
                self.format == CursorFormat::Dict,
                rows.columns.len() <= 4,
            ) {
                (sqlaero_core::result::value::RowEncoding::Text, true, _) => self
                    .stream_materialize::<true, true, false>(
                        py,
                        rows,
                        count,
                        one,
                        keys.as_ref(),
                        budget,
                    )?,
                (sqlaero_core::result::value::RowEncoding::Binary, true, _) => self
                    .stream_materialize::<true, true, true>(
                        py,
                        rows,
                        count,
                        one,
                        keys.as_ref(),
                        budget,
                    )?,
                (sqlaero_core::result::value::RowEncoding::Text, false, true) => self
                    .stream_materialize::<true, false, false>(py, rows, count, one, None, budget)?,
                (sqlaero_core::result::value::RowEncoding::Binary, false, true) => self
                    .stream_materialize::<true, false, true>(py, rows, count, one, None, budget)?,
                (sqlaero_core::result::value::RowEncoding::Text, false, false) => self
                    .stream_materialize::<false, false, false>(
                        py, rows, count, one, None, budget,
                    )?,
                (sqlaero_core::result::value::RowEncoding::Binary, false, false) => self
                    .stream_materialize::<false, false, true>(py, rows, count, one, None, budget)?,
            }
        };
        control::checkpoint(py, budget.map(|budget| budget as &dyn control::Checkpoint))?;
        validate()?;
        let mut state = self.navigation_state(py)?;
        rows.skip(count);
        state.update_stream_position(rows);
        state.page_hint = hint;
        Ok(output)
    }

    pub(crate) fn finish_stream(
        &self,
        py: Python<'_>,
        rows: &mut StreamRows,
        total: usize,
    ) -> PyResult<()> {
        if rows.position.checked_add(rows.available) != Some(total) {
            return Err(errors::internal_state(
                py,
                "Stream position and cached rows do not match the confirmed row count",
            ));
        }
        rows.finish(total);
        self.sync_stream_position(py, rows)
    }

    pub(crate) fn sync_stream_position(&self, py: Python<'_>, rows: &StreamRows) -> PyResult<()> {
        self.lock(py)?.update_stream_position(rows);
        Ok(())
    }

    pub(crate) fn skip_stream_cached(
        &self,
        py: Python<'_>,
        rows: &mut StreamRows,
        count: usize,
    ) -> PyResult<usize> {
        py.check_signals()?;
        let mut state = self.navigation_state(py)?;
        let skipped = rows.skip(count);
        state.update_stream_position(rows);
        Ok(skipped)
    }

    /// The real send handoff clears only this Cursor's current result. Calling
    /// this during local validation would incorrectly destroy a valid old row.
    pub(crate) fn clear_result(&self, py: Python<'_>) -> PyResult<()> {
        let old = {
            let mut state = self.lock(py)?;
            state.columnar = None;
            let old_metadata = state.metadata.take();
            let old_columns = state.columns.take();
            state.position = 0;
            state.page_hint = 0;
            state.total = 0;
            state.abandoned = false;
            (state.data.take(), old_metadata, old_columns)
        };
        drop(old);
        Ok(())
    }
    /// Confirmed end of a sequence keeps only its final metadata/counters;
    /// explicitly abandoned native rows cannot later be recovered by scroll.
    pub(crate) fn end_set(&self, py: Python<'_>) -> PyResult<()> {
        let released = {
            let mut state = self.lock(py)?;
            state.position = state.total;
            state.abandoned = true;
            state.data.take()
        };
        drop(released);
        Ok(())
    }

    pub(crate) fn metadata(&self, py: Python<'_>) -> PyResult<Option<Arc<metadata::Snapshot>>> {
        Ok(self.lock(py)?.metadata.clone())
    }

    pub(crate) fn scroll_absolute(
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        mode: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        if !crate::py_util::check_index_capable(value) {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "scroll value must support __index__; bool is not accepted",
            ));
        }
        let mode = mode
            .map(|value| value.extract::<&str>())
            .transpose()?
            .unwrap_or("relative");
        let absolute = match mode {
            "relative" => false,
            "absolute" => true,
            _ => {
                return Err(errors::builtin_message::<PyValueError>(
                    py,
                    "scroll mode must be 'relative' or 'absolute'",
                ));
            }
        };
        Ok(absolute)
    }

    pub(crate) fn scroll_offset(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        overflow_message: &'static str,
    ) -> PyResult<i128> {
        // Callers hold only the operation permit, with no locked state.
        let index = if let Ok(integer) = value.cast::<pyo3::types::PyInt>() {
            integer.clone()
        } else {
            crate::py_util::number_index(value)?
        };
        self.open(py)?;
        match index.extract::<i128>() {
            Err(error) if error.is_instance_of::<PyOverflowError>(py) => Err(
                errors::builtin_message::<pyo3::exceptions::PyIndexError>(py, overflow_message),
            ),
            result => result,
        }
    }

    pub(crate) fn scroll(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        absolute: bool,
    ) -> PyResult<()> {
        let _operation = self.operation(py)?;
        self.scroll_owned(py, value, absolute)
    }

    pub(crate) fn scroll_owned(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        absolute: bool,
    ) -> PyResult<()> {
        self.open(py)?;
        let offset =
            self.scroll_offset(py, value, "scroll target is outside the current result")?;
        py.check_signals()?;
        let mut state = self.navigation_state(py)?;
        if state.metadata.is_none() || state.abandoned {
            drop(state);
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Cursor has no current row result to scroll",
            ));
        }
        let target = if absolute {
            Some(offset)
        } else {
            (state.position as i128).checked_add(offset)
        };
        let Some(target) = target.filter(|target| *target >= 0 && *target <= state.total as i128)
        else {
            drop(state);
            return Err(errors::builtin_message::<pyo3::exceptions::PyIndexError>(
                py,
                "scroll target is outside the current result; the position is unchanged",
            ));
        };
        state.position = target as usize;
        state.page_hint = 0;
        Ok(())
    }

    pub(crate) fn set_arraysize(&self, py: Python<'_>, value: usize) -> PyResult<()> {
        self.lock(py)?.arraysize = value;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn annotate_decode_error(
        reader: Option<&Self>,
        py: Python<'_>,
        error: &PyErr,
        value: &[u8],
        row_index: usize,
        column_index: usize,
        start: usize,
    ) {
        let key = reader
            .and_then(|reader| reader.state.lock().ok())
            .and_then(|state| state.metadata.clone())
            .and_then(|metadata| metadata.diagnostic_key(py, column_index));
        let key = key.as_ref().and_then(|key| key.to_str().ok());
        // Unicode errors already carry the exact offending bytes.
        let preview = (!error.is_instance_of::<PyUnicodeDecodeError>(py))
            .then(|| crate::py_util::binary_diagnostic("field", value, 24));
        let key_note = |formatter: &mut std::fmt::Formatter<'_>| {
            if let Some(key) = &key {
                write!(formatter, " (key={key})")?;
            }
            Ok(())
        };
        let preview_note = |formatter: &mut std::fmt::Formatter<'_>| {
            if let Some(preview) = &preview {
                write!(formatter, "; {preview}")?;
            }
            Ok(())
        };
        errors::note_format(
            py,
            error,
            format_args!(
                "while decoding result row {row_index}, column {column_index}{}; fetch position remains {start}{}",
                std::fmt::from_fn(key_note),
                std::fmt::from_fn(preview_note),
            ),
        );
    }

    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "wide rows reuse only empty storage across checked row decodes"
    )]
    fn wide_row_tuple<'py, const BINARY: bool>(
        &self,
        py: Python<'py>,
        data: &RowSource<'_>,
        fields: sqlaero_core::result::text::RowRef<'_>,
        types: &OutputTypes,
        row_index: usize,
        start: usize,
        progress: &mut FetchProgress,
        scratch: &mut Vec<Py<PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let budget = data.budget.map(|budget| budget as &dyn control::Checkpoint);
        let reader = Some(self);
        let mut decode = row_decoder!(
            reader, py, data, fields, types, row_index, start, progress, budget
        );
        // A failed row must drop its values before the enclosing result.
        let mut values = std::mem::take(scratch);
        values
            .try_reserve(fields.len())
            .map_err(|_| errors::memory_error(py))?;
        for (index, (cell, plan)) in fields.iter().zip(data.plans.iter()).enumerate() {
            values.push(decode(index, cell, *plan)?.unbind());
        }
        let row = crate::py_util::tuple_from_ready_vec_reuse(py, &mut values)?;
        *scratch = values;
        if row_index.is_multiple_of(64) {
            control::checkpoint(
                py,
                data.budget.map(|budget| budget as &dyn control::Checkpoint),
            )?;
        }
        Ok(row.into_any())
    }

    /// Decode one row using the same checked field converter for both
    /// strategies. Const specialization removes per-row strategy branches.
    #[inline(always)]
    #[expect(
        clippy::too_many_arguments,
        reason = "one shared field loop preserves atomic position and common diagnostics for both final row formats"
    )]
    fn row_tuple<'py, const DIRECT: bool, const DICT: bool, const BINARY: bool>(
        reader: Option<&Self>,
        py: Python<'py>,
        data: &RowSource<'_>,
        fields: sqlaero_core::result::text::RowRef<'_>,
        types: &OutputTypes,
        row_index: usize,
        start: usize,
        progress: &mut FetchProgress,
        keys: Option<&Bound<'py, PyTuple>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let budget = data.budget.map(|budget| budget as &dyn control::Checkpoint);
        let mut decode = row_decoder!(
            reader, py, data, fields, types, row_index, start, progress, budget
        );
        let row = if DICT {
            let keys = keys.ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "dictionary row keys are unavailable",
                )
            })?;
            let row = crate::py_util::dict_new(py)?;
            for (index, (cell, plan)) in fields.iter().zip(data.plans.iter()).enumerate() {
                row.set_item(keys.get_borrowed_item(index)?, decode(index, cell, *plan)?)?;
            }
            row.into_any()
        } else if DIRECT {
            let mut values = fields
                .iter()
                .zip(data.plans.iter())
                .enumerate()
                .map(|(index, (cell, plan))| decode(index, cell, *plan));
            let length = values.len();
            let mut next = || {
                values.next().unwrap_or_else(|| {
                    Err(errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "native row ended early",
                    ))
                })
            };
            // This existing specialization admits at most four fields. Decode
            // those final values before allocating the row tuple; stack arrays
            // need neither a heap buffer nor GC registration transitions.
            match length {
                0 => crate::py_util::tuple_from_ready(py, []),
                1 => crate::py_util::tuple_from_ready(py, [next()?]),
                2 => crate::py_util::tuple_from_ready(py, [next()?, next()?]),
                3 => crate::py_util::tuple_from_ready(py, [next()?, next()?, next()?]),
                4 => crate::py_util::tuple_from_ready(py, [next()?, next()?, next()?, next()?]),
                _ => Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "native narrow row exceeds its prepared width",
                )),
            }?
            .into_any()
        } else {
            let mut values = Vec::new();
            values
                .try_reserve(fields.len())
                .map_err(|_| errors::memory_error(py))?;
            for (index, (cell, plan)) in fields.iter().zip(data.plans.iter()).enumerate() {
                values.push(decode(index, cell, *plan)?.unbind());
            }
            crate::py_util::tuple_from_ready_vec(py, values)?.into_any()
        };
        if row_index.is_multiple_of(64) {
            control::checkpoint(py, budget)?;
        }
        Ok(row)
    }

    /// Materialize the final result without changing the caller's position.
    /// The buffered specialization preserves the old wide-row ownership graph;
    /// the direct specialization hides unfinished tuples across callbacks.
    fn materialize<'py, const DIRECT: bool, const DICT: bool, const BINARY: bool>(
        &self,
        py: Python<'py>,
        data: &RowSource<'_>,
        types: &OutputTypes,
        range: std::ops::Range<usize>,
        one: bool,
        keys: Option<&Bound<'py, PyTuple>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let start = range.start;
        let mut progress = FetchProgress::default();
        let mut hint = data.hint.get();
        let mut page = data
            .rows
            .page_rows(start, &mut hint)
            .ok_or_else(|| errors::internal_state(py, "native row location is unavailable"))?;
        let mut decode = |index, fields| {
            Self::row_tuple::<DIRECT, DICT, BINARY>(
                Some(self),
                py,
                data,
                fields,
                types,
                index,
                start,
                &mut progress,
                keys,
            )
        };
        if DIRECT && range.len() <= page.len() {
            data.hint.set(hint);
            let mut rows = range.zip(page).map(|(index, fields)| decode(index, fields));
            if one || rows.len() == 1 {
                let row = rows
                    .next()
                    .ok_or_else(|| errors::internal_state(py, "empty result page"))??;
                return if one {
                    Ok(row)
                } else {
                    crate::py_util::tuple_from_ready(py, [row]).map(Bound::into_any)
                };
            }
            return crate::py_util::tuple_from_values(py, rows).map(Bound::into_any);
        }
        let count = range.len();
        let mut rows = range.map(|index| {
            let fields = if let Some(row) = page.next() {
                row
            } else {
                page = data.rows.page_rows(index, &mut hint).ok_or_else(|| {
                    errors::internal_state(py, "native row location is unavailable")
                })?;
                page.next()
                    .ok_or_else(|| errors::internal_state(py, "empty native page"))?
            };
            decode(index, fields)
        });
        if DIRECT {
            let result = crate::py_util::tuple_from_values(py, rows)?;
            data.hint.set(hint);
            Ok(result.into_any())
        } else {
            let mut result = Vec::new();
            result
                .try_reserve(count)
                .map_err(|_| errors::memory_error(py))?;
            for row in rows.by_ref() {
                result.push(row?.unbind());
            }
            data.hint.set(hint);
            if one {
                result
                    .pop()
                    .map(|value| value.into_bound(py))
                    .ok_or_else(|| {
                        errors::client(
                            py,
                            ClientErrorCode::InternalState,
                            "single-row output is unavailable",
                        )
                    })
            } else {
                crate::py_util::tuple_from_ready_vec(py, result).map(Bound::into_any)
            }
        }
    }

    #[inline(always)]
    fn materialize_wide<'py, const BINARY: bool>(
        &self,
        py: Python<'py>,
        data: &RowSource<'_>,
        types: &OutputTypes,
        range: std::ops::Range<usize>,
        one: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let start = range.start;
        let mut progress = FetchProgress::default();
        let mut hint = data.hint.get();
        let mut page = data
            .rows
            .page_rows(start, &mut hint)
            .ok_or_else(|| errors::internal_state(py, "native row location is unavailable"))?;
        let mut scratch = Vec::new();
        let mut result = Vec::new();
        result
            .try_reserve(range.len())
            .map_err(|_| errors::memory_error(py))?;
        for index in range {
            let fields = if let Some(row) = page.next() {
                row
            } else {
                page = data.rows.page_rows(index, &mut hint).ok_or_else(|| {
                    errors::internal_state(py, "native row location is unavailable")
                })?;
                page.next()
                    .ok_or_else(|| errors::internal_state(py, "empty native page"))?
            };
            result.push(
                self.wide_row_tuple::<BINARY>(
                    py,
                    data,
                    fields,
                    types,
                    index,
                    start,
                    &mut progress,
                    &mut scratch,
                )?
                .unbind(),
            );
        }
        drop(scratch);
        data.hint.set(hint);
        if one {
            result
                .pop()
                .map(|value| value.into_bound(py))
                .ok_or_else(|| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "single-row output is unavailable",
                    )
                })
        } else {
            crate::py_util::tuple_from_ready_vec(py, result).map(Bound::into_any)
        }
    }

    fn materialize_format<'py, const BINARY: bool>(
        &self,
        py: Python<'py>,
        data: &RowSource<'_>,
        vector: bool,
        range: std::ops::Range<usize>,
        one: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let snapshot;
        let types = if vector {
            snapshot = self.snapshot(py)?;
            snapshot.borrow(py)
        } else {
            self.types.borrow(py)
        };
        // Select a monomorphized strategy once per fetch. Wide rows keep
        // the original field and result buffers, outside the narrow fast path.
        if self.format == CursorFormat::Dict {
            let metadata = { self.lock(py)?.metadata.clone() };
            let metadata = metadata.ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "dictionary result metadata is unavailable",
                )
            })?;
            let keys = metadata.key_tuple(py)?;
            self.materialize::<true, true, BINARY>(py, data, &types, range, one, Some(&keys))
        } else if data.plans.len() <= 4 {
            self.materialize::<true, false, BINARY>(py, data, &types, range, one, None)
        } else {
            self.materialize_wide::<BINARY>(py, data, &types, range, one)
        }
    }

    pub(crate) fn read<'py>(
        &self,
        py: Python<'py>,
        count: Option<usize>,
        one: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _operation = self.operation(py)?;
        self.read_owned(py, count, one)
    }

    /// The caller already holds this Reader's operation for state selection and
    /// the complete read. No connection check is added to local buffered rows.
    /// Streaming consumers release a completely delivered buffered prefix at
    /// EOF; ordinary buffered cursors retain it for their approved navigation.
    pub(crate) fn release_consumed(&self) {
        let released = match self.state.lock() {
            Ok(mut state) if state.position == state.total => state.data.take(),
            Ok(_) => None,
            Err(error) => error.into_inner().data.take(),
        };
        drop(released);
    }
    /// Skip a known buffered prefix for an SS cursor without creating values.
    /// The outer Cursor holds its operation; an out-of-range forward target
    /// keeps the actual consumed EOF rather than inventing a rollback.
    pub(crate) fn forward_to(&self, py: Python<'_>, target: usize) -> PyResult<()> {
        py.check_signals()?;
        let mut state = self.navigation_state(py)?;
        if state.metadata.is_none() || state.abandoned {
            drop(state);
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Cursor has no current row result to scroll",
            ));
        }
        if target < state.position {
            drop(state);
            return Err(errors::client(
                py,
                ClientErrorCode::UnsupportedCapability,
                "Streaming cursors support forward navigation only",
            ));
        }
        state.position = target.min(state.total);
        let actual = state.position;
        let released = if actual == state.total {
            state.data.take()
        } else {
            None
        };
        drop(state);
        drop(released);
        if actual != target {
            return Err(errors::builtin_format::<pyo3::exceptions::PyIndexError>(
                py,
                format_args!(
                    "scroll target {target} is beyond EOF; the streaming cursor actually skipped to position {actual}"
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn read_owned<'py>(
        &self,
        py: Python<'py>,
        count: Option<usize>,
        one: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.open(py)?;
        py.check_signals()?;
        let current = {
            let state = self.lock(py)?;
            state.metadata.as_ref().map(|_| {
                let end = count.map_or(state.total, |count| {
                    state.position.saturating_add(count).min(state.total)
                });
                (state.data.clone(), state.position, end, state.page_hint)
            })
        };
        let Some((data, start, end, hint)) = current else {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Cursor has no current row result",
            ));
        };
        if self.format.provider().is_some() && (start != end || !one) {
            let layout = self.layout(py)?;
            let slice = data.as_ref().map(|data| RowSlice {
                batch: &data.rows,
                range: start..end,
                first_row: start,
            });
            let output = layout.build(py, self.snapshot(py)?.get(), slice.as_slice(), None)?;
            self.validate_output(py, &output, end - start)?;
            py.check_signals()?;
            self.lock(py)?.position = end;
            return Ok(output.into_committed(py));
        }
        if start == end {
            return Ok(if one {
                py.None().into_bound(py)
            } else {
                PyTuple::empty(py).into_any()
            });
        }
        let Some(data) = data else {
            return Err(errors::client(
                py,
                ClientErrorCode::InternalState,
                "unread Cursor rows have no native owner",
            ));
        };
        // Choose the wire representation once per fetch, leaving the existing
        // text specialization free of a per-field binary dispatch branch.
        let source = RowSource {
            hint: std::cell::Cell::new(hint),
            rows: &data.rows,
            plans: &data.plans,
            budget: None,
        };
        let output = match data.rows.encoding {
            sqlaero_core::result::value::RowEncoding::Text => {
                self.materialize_format::<false>(py, &source, data.vector, start..end, one)?
            }
            sqlaero_core::result::value::RowEncoding::Binary => {
                self.materialize_format::<true>(py, &source, data.vector, start..end, one)?
            }
        };
        py.check_signals()?;
        // Buffered navigation retains this current set's native rows at EOF.
        // Explicit nextset, a real new send handoff, close and final ownership
        // release remain the only boundaries which discard its row storage.
        let mut state = self.lock(py)?;
        state.position = end;
        state.page_hint = source.hint.get();
        Ok(output)
    }
}

#[pymethods]
impl Reader {
    /// Return the next complete tuple row, or None after a valid result ends.
    pub(crate) fn fetchone<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.read(py, Some(1), true)
            .map_err(|error| errors::at(py, error, "cursor.fetchone"))
    }
    /// Return at most size tuple rows atomically. None uses saved arraysize.
    #[pyo3(signature = (size=None))]
    pub(crate) fn fetchmany<'py>(
        &self,
        py: Python<'py>,
        size: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let size = self.fetch_size(py, size)?;
        self.read(py, Some(size), false)
            .map_err(|error| errors::at(py, error, "cursor.fetchmany"))
    }
    /// Return all remaining tuple rows, committing position only after success.
    pub(crate) fn fetchall<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.read(py, None, false)
            .map_err(|error| errors::at(py, error, "cursor.fetchall"))
    }
    /// Permanently retire this reader locally. Saved metadata remains readable.
    pub(crate) fn close(&self, py: Python<'_>) -> PyResult<()> {
        let _operation = self.operation(py)?;
        let _ = self.lifecycle.retire();
        self.release_retired_rows();
        Ok(())
    }
    #[getter]
    fn closed(&self) -> bool {
        self.lifecycle.is_retired()
    }
    /// Internal verification position, not an additional public Cursor API.
    #[getter]
    pub(crate) fn position(&self, py: Python<'_>) -> PyResult<usize> {
        Ok(self.lock(py)?.position)
    }
    /// Actual cached column labels, without preparing unique lookup keys.
    #[getter]
    fn names<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        let Some(metadata) = self.metadata(py)? else {
            return Ok(PyTuple::empty(py));
        };
        metadata.names(py)
    }
    /// Immutable metadata for the current result; usable after close. Creating
    /// this view does not materialize labels, keys, or ColumnInfo objects.
    #[getter]
    pub(crate) fn columns(&self, py: Python<'_>) -> PyResult<Py<metadata::Columns>> {
        let snapshot = {
            let state = self.lock(py)?;
            if let Some(value) = &state.columns {
                return Ok(value.clone_ref(py));
            }
            state.metadata.clone()
        };
        let view = match &snapshot {
            Some(snapshot) => Arc::clone(snapshot),
            None => metadata::Snapshot::new(py, None, OutputCodec::for_collation(255), true)?,
        };
        let value = Py::new(py, metadata::Columns::new(view))?;
        let mut state = self.lock(py)?;
        let current = match (&snapshot, &state.metadata) {
            (Some(before), Some(now)) => Arc::ptr_eq(before, now),
            (None, None) => true,
            _ => false,
        };
        if current {
            if let Some(value) = &state.columns {
                return Ok(value.clone_ref(py));
            }
            state.columns = Some(value.clone_ref(py));
        }
        Ok(value)
    }
    /// PEP 249 seven-field tuples from the same execution-time metadata.
    #[getter]
    pub(crate) fn description<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        match self.metadata(py)? {
            Some(metadata) => metadata.description(py),
            None => Ok(py.None().into_bound(py)),
        }
    }
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }
    fn __next__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let value = self.fetchone(py)?;
        if value.is_none() {
            Err(PyStopIteration::new_err(()))
        } else {
            Ok(value)
        }
    }
}

#[cfg(test)]
#[test]
fn unfinished_stream_deadline_stops_after_the_first_slow_decimal() {
    use pyo3::types::PyDict;
    use sqlaero_core::protocol::CapabilityFlags;
    use sqlaero_core::result::text::{Receiver, Response};
    use sqlaero_core::transport::deadline::TimeoutKind;
    use std::time::Duration;

    Python::initialize();
    Python::attach(|py| {
        let namespace = PyDict::new(py);
        py.run(
            c"import time\ncalls = []\nclass SlowDecimal:\n def __new__(cls, value):\n  calls.append(value)\n  if len(calls) == 1: time.sleep(0.12)\n  return value",
            Some(&namespace),
            None,
        )
        .unwrap();
        let decimal = namespace.get_item("SlowDecimal").unwrap().unwrap();
        let types = OutputTypes::new(decimal.cast_into().unwrap().unbind());
        let reader = Reader::empty(Py::new(py, types).unwrap());
        let capabilities =
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
        let mut receiver = Receiver::isolated(capabilities, 1_000_000).unwrap();
        receiver.push(&[2]).unwrap();
        for name in *b"ab" {
            let column = [
                3, b'd', b'e', b'f', 0, 0, 0, 1, name, 0, 12, 63, 0, 32, 0, 0, 0, 246, 0, 0, 0, 0,
                0,
            ];
            receiver.push(&column).unwrap();
        }
        receiver.push(b"\x031.2\x033.4").unwrap();
        receiver.push(b"\x035.6\x037.8").unwrap();
        let Some(Response::Rows(rows)) = receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap() else {
            panic!("the parser must supply a row batch");
        };
        let _operation = reader.operation(py).unwrap();
        let mut stream = reader
            .stream_header(
                py,
                Header {
                    columns: Arc::clone(&rows.columns),
                    encoding: rows.encoding,
                    metadata_status: rows.metadata_status,
                },
                Options::default(),
                OutputCodec::utf8(),
            )
            .unwrap();
        stream.reserve_batch().unwrap();
        stream.push(rows.rows).unwrap();
        let budget = IoBudget::new(
            TimeoutKind::Operation,
            Some(Duration::from_millis(50)),
            None,
            None,
        );
        let timeout = reader
            .stream_read(py, &mut stream, Some(2), false, &budget, || Ok(()))
            .unwrap_err();
        assert!(timeout.is_instance_of::<errors::OperationalTimeoutError>(py));
        let calls = namespace.get_item("calls").unwrap().unwrap();
        assert_eq!(calls.extract::<Vec<String>>().unwrap(), ["1.2"]);
        assert_eq!((stream.available(), stream.position()), (2, 0));
        assert_eq!(reader.lock(py).unwrap().position, 0);

        stream.finish(2);
        let local = IoBudget::new(TimeoutKind::Operation, None, None, None);
        assert_eq!(
            reader
                .stream_read(py, &mut stream, None, false, &local, || Ok(()))
                .unwrap()
                .extract::<((String, String), (String, String))>()
                .unwrap(),
            (("1.2".into(), "3.4".into()), ("5.6".into(), "7.8".into()))
        );
        assert_eq!((stream.available(), stream.position()), (0, 2));
    });
}

#[cfg(test)]
mod columnar_tests {
    use super::*;
    use crate::{connection::tests::connected_pair_with_limit, cursor::*};
    use pyo3::types::PyDict;
    use std::io::{Read, Write};

    fn column(name: u8, code: u8) -> Vec<u8> {
        let mut field = b"\x03def\x02db\x01t\x01t".to_vec();
        field.extend_from_slice(&[
            1, name, 1, name, 12, 63, 0, 255, 0, 0, 0, code, 0, 0, 0, 0, 0,
        ]);
        field
    }

    fn packets(peer: &mut std::net::TcpStream, sets: &[(u8, usize)]) {
        let mut seq = 1;
        let mut send = |data: &[u8]| {
            peer.write_all(&[data.len() as u8, 0, 0, seq]).unwrap();
            peer.write_all(data).unwrap();
            seq += 1;
        };
        for (i, &(name, count)) in sets.iter().enumerate() {
            send(&[1]);
            let field = column(name, 3);
            send(&field);
            send(&[254, 0, 0, 2, 0]);
            for v in 0..count {
                send(&[1, b'1' + v as u8]);
            }
            send(&[254, 0, 0, if i + 1 == sets.len() { 2 } else { 10 }, 0]);
        }
    }

    fn blob_wire(peer: &mut std::net::TcpStream, set: bool, values: &[Vec<u8>]) {
        let mut field = column(b'x', if set { 254 } else { 252 });
        let (collation, length, flags): (u16, u32, u16) = if set {
            (45, 1020, 0x800)
        } else {
            (63, 65535, 144)
        };
        field[16..18].copy_from_slice(&collation.to_le_bytes());
        field[18..22].copy_from_slice(&length.to_le_bytes());
        field[23..25].copy_from_slice(&flags.to_le_bytes());
        field_wire(peer, &field, values);
    }
    fn field_wire(peer: &mut std::net::TcpStream, field: &[u8], values: &[Vec<u8>]) {
        let mut seq = 1u8;
        let mut wire = Vec::new();
        let mut send = |payload: &[u8]| {
            let mut header = (payload.len() as u32).to_le_bytes();
            header[3] = seq;
            wire.extend_from_slice(&header);
            wire.extend_from_slice(payload);
            seq = seq.wrapping_add(1);
        };
        send(&[1]);
        send(field);
        send(&[254, 0, 0, 2, 0]);
        for raw in values {
            let mut packet = if raw.len() < 251 {
                vec![raw.len() as u8]
            } else if raw.len() > 65535 {
                vec![
                    253,
                    raw.len() as u8,
                    (raw.len() >> 8) as u8,
                    (raw.len() >> 16) as u8,
                ]
            } else {
                vec![252, raw.len() as u8, (raw.len() >> 8) as u8]
            };
            packet.extend_from_slice(raw);
            send(&packet);
        }
        send(&[254, 0, 0, 2, 0]);
        peer.write_all(&wire).unwrap();
    }

    fn wide_rows(
        peer: std::net::TcpStream,
        binary: bool,
        widths: Vec<usize>,
    ) -> std::net::TcpStream {
        let id = column(b'i', 3);
        let mut blob = column(b'b', 252);
        blob[18..22].copy_from_slice(&(2u32 << 20).to_le_bytes());
        blob[23..25].copy_from_slice(&144u16.to_le_bytes());
        send_wide_rows(peer, binary, &widths, &id, &blob)
    }

    fn send_wide_rows(
        mut peer: std::net::TcpStream,
        binary: bool,
        widths: &[usize],
        id: &[u8],
        blob: &[u8],
    ) -> std::net::TcpStream {
        let mut wire = Vec::new();
        let mut send = |seq: u8, payload: &[u8]| {
            let mut header = (payload.len() as u32).to_le_bytes();
            header[3] = seq;
            wire.extend_from_slice(&header);
            wire.extend_from_slice(payload);
        };
        let eof = [254, 0, 0, 2, 0];
        if binary {
            send(1, &[0, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0]);
            send(2, id);
            send(3, blob);
            send(4, &eof);
        }
        send(1, &[2]);
        send(2, id);
        send(3, blob);
        send(4, &eof);
        for (i, &width) in widths.iter().enumerate() {
            let mut row = Vec::new();
            if binary {
                row.extend_from_slice(&[0, 0]);
                row.extend_from_slice(&(i as i32 + 1).to_le_bytes());
            } else {
                let value = (i + 1).to_string();
                row.push(value.len() as u8);
                row.extend_from_slice(value.as_bytes());
            }
            let size = (width as u32).to_le_bytes();
            match width {
                0..=250 => row.push(size[0]),
                251..=65535 => row.extend_from_slice(&[252, size[0], size[1]]),
                _ => row.extend_from_slice(&[253, size[0], size[1], size[2]]),
            }
            row.resize(row.len() + width, b'x');
            send(5 + i as u8, &row);
        }
        send(5 + widths.len() as u8, &eof);
        peer.write_all(&wire).unwrap();
        peer
    }

    #[test]
    fn s4_r1_single_frame_boundary() -> PyResult<()> {
        use crate::connection::tests::connected_pair_with_limits;
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let mut failures = Vec::new();
            for cls in ["SSArrowCursor", "SSPandasCursor", "SSPolarsCursor"] {
                if cls != "SSPolarsCursor" && crate::providers::skip_missing_pyarrow(py)? {
                    continue;
                }
                // Account for the small-row copy on both sides of 16 KiB.
                // The read segment size no longer changes the frame charge.
                for (limit, binary, width, pause) in [
                    (64 << 10, false, 12000, false),
                    (64 << 10, false, 16379, true),
                    (64 << 10, true, 16375, true),
                    (64 << 10, true, 16376, true),
                    (80 << 10, false, 16379, false),
                    (80 << 10, true, 16375, false),
                    (80 << 10, true, 16376, false),
                    (80 << 10, true, 18000, true),
                ] {
                    let (owner, peer) =
                        connected_pair_with_limits(py, limit, 512 << 20, DEFAULT_PACKET);
                    let pool = owner.borrow(py).native.result_pool.clone();
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("prepared", binary)?;
                    let c = owner.bind(py).call_method(
                        "cursor",
                        (module.getattr(cls)?,),
                        Some(&kwargs),
                    )?;
                    let field = |name, code, length: u32, flags: u16| {
                        let mut data = column(name, code);
                        data[18..22].copy_from_slice(&length.to_le_bytes());
                        data[23..25].copy_from_slice(&flags.to_le_bytes());
                        // Keep the one-byte database label of the wire fixture.
                        data[4] = 1;
                        data.remove(6);
                        data
                    };
                    let _peer = send_wide_rows(
                        peer,
                        binary,
                        &[width],
                        &field(b'i', 3, 11, 0),
                        &field(b'b', 252, 65535, 144),
                    );
                    c.call_method1("execute", ("SELECT i,b FROM t",))?;
                    let result = c.call_method0("fetchall");
                    assert!(!owner.borrow(py).native.is_closed());
                    let row = if pause {
                        let error = result.unwrap_err();
                        assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65538);
                        c.call_method1("fetchmany", (1,))?
                    } else {
                        match result {
                            Ok(row) => row,
                            Err(error) => {
                                failures
                                    .push(format!("{cls} binary={binary} width={width}: {error}"));
                                continue;
                            }
                        }
                    };
                    let list = if cls == "SSArrowCursor" {
                        "to_pylist"
                    } else {
                        "to_list"
                    };
                    assert_eq!(
                        row.get_item("i")?
                            .call_method0(list)?
                            .extract::<Vec<usize>>()?,
                        [1]
                    );
                    assert_eq!(
                        row.get_item("b")?
                            .call_method0(list)?
                            .extract::<Vec<Vec<u8>>>()?,
                        [vec![b'x'; width]]
                    );
                    drop(row);
                    assert!(c.call_method0("fetchone")?.is_none());
                    assert!(owner.borrow(py).native.try_command().is_ok());
                    drop(c);
                    assert_eq!(pool.used(), 0);
                }
            }
            assert!(failures.is_empty(), "{failures:#?}");
            Ok(())
        })
    }

    #[test]
    fn s4_r1_protocol_row_widths() -> PyResult<()> {
        use sqlaero_core::{
            memory::{Pool, Scope},
            protocol::CapabilityFlags,
            result::{
                text::{Receiver, Response},
                value::RowEncoding::{Binary, Text},
            },
            transport::deadline::TimeoutKind,
        };
        Python::initialize();
        Python::attach(|py| {
            let (owner, _peer) = connected_pair_with_limit(py, 8 << 20);
            let reader = Reader::with_format(
                owner.borrow(py).output_types().clone_ref(py),
                CursorFormat::Arrow,
            );
            let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
            let mut failures = Vec::new();
            let mut check = |encoding, code, packet: &[u8]| -> PyResult<()> {
                let mut receiver = Receiver::with_encoding(
                    CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                    Scope::new(Pool::new(8 << 20), 8 << 20).unwrap(),
                    false,
                    encoding,
                )
                .unwrap();
                receiver.push(&[1]).unwrap();
                receiver.push(&column(b'x', code)).unwrap();
                receiver.push(packet).unwrap();
                let Some(Response::Rows(result)) = receiver.push(b"\xfe\0\0\x02\0\0\0").unwrap()
                else {
                    panic!("expected a row")
                };
                let header = Header {
                    columns: result.columns.clone(),
                    encoding: result.encoding,
                    metadata_status: result.metadata_status,
                };
                let options = Options {
                    use_decimal: false,
                    decode_json: false,
                    ..Options::default()
                };
                let _rows = reader.stream_header(py, header, options, OutputCodec::utf8())?;
                let layout = reader.layout(py)?;
                let cost = Reader::row_credit(py, &layout, &result.rows, 0, &budget)?;
                if cost.wire_bytes != packet.len() {
                    failures.push((encoding, code, packet.len(), cost.wire_bytes));
                }
                Ok(())
            };
            for (code, n) in [
                (1, 1),
                (2, 2),
                (3, 4),
                (4, 4),
                (5, 8),
                (8, 8),
                (9, 4),
                (13, 2),
            ] {
                check(Binary, code, &vec![0; 2 + n])?;
                check(Text, code, b"\x011")?;
            }
            for code in [7, 10, 12, 14] {
                check(Binary, code, &[0, 0, 4, 0xe8, 7, 1, 2])?;
                check(Text, code, b"\x0a2024-01-02")?;
            }
            check(Binary, 11, &[0, 0, 8, 0, 0, 0, 0, 0, 1, 2, 3])?;
            check(Text, 11, b"\x0801:02:03")?;
            for code in [0, 15, 16, 242].into_iter().chain(245..=255) {
                check(Binary, code, b"\0\0\x011")?;
                check(Text, code, b"\x011")?;
            }
            check(Binary, 6, &[0, 0])?;
            check(Binary, 3, &[0, 4])?;
            check(Text, 3, &[251])?;
            for (width, prefix) in [
                (0, &[0][..]),
                (250, &[250]),
                (251, &[252, 251, 0]),
                (65535, &[252, 255, 255]),
                (65536, &[253, 0, 0, 1]),
            ] {
                let mut data = prefix.to_vec();
                data.resize(prefix.len() + width, b'x');
                check(Text, 252, &data)?;
                check(Binary, 252, &[&[0, 0][..], &data].concat())?;
            }
            assert!(
                failures.is_empty(),
                "(encoding, type, actual, measured): {failures:?}"
            );
            Ok(())
        })
    }

    #[test]
    fn s4_wide_frame_retry() -> PyResult<()> {
        use crate::connection::tests::connected_pair_with_limits;
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let mut mixed = vec![65536; 10];
            mixed[0] = 1;
            for (limit, widths) in [
                (524288, mixed),
                (128 << 10, vec![40 << 10; 6]),
                (256 << 10, vec![80 << 10; 6]),
                (524288, [65536, 1].repeat(6)),
                (6 << 20, vec![1536 << 10; 5]),
            ] {
                for cls in ["SSArrowCursor", "SSPandasCursor", "SSPolarsCursor"] {
                    if cls != "SSPolarsCursor" && crate::providers::skip_missing_pyarrow(py)? {
                        continue;
                    }
                    for binary in [false, true] {
                        let (owner, peer) =
                            connected_pair_with_limits(py, limit, 512 << 20, DEFAULT_PACKET);
                        let pool = owner.borrow(py).native.result_pool.clone();
                        let base = pool.used();
                        let kwargs = PyDict::new(py);
                        kwargs.set_item("prepared", binary)?;
                        let c = owner.bind(py).call_method(
                            "cursor",
                            (module.getattr(cls)?,),
                            Some(&kwargs),
                        )?;
                        let sizes = widths.clone();
                        let writer = std::thread::spawn(move || wide_rows(peer, binary, sizes));
                        c.call_method1("execute", ("SELECT i, b FROM t",))?;
                        let error = c.call_method0("fetchall").unwrap_err();
                        assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65538);
                        assert!(
                            !owner.borrow(py).native.is_closed(),
                            "{cls} binary={binary} limit={limit} {error}"
                        );
                        drop(error);
                        let list = if cls == "SSArrowCursor" {
                            "to_pylist"
                        } else {
                            "to_list"
                        };
                        for (i, &width) in widths.iter().enumerate() {
                            let row = if i % 2 == 0 {
                                c.call_method0("fetchone")?
                            } else {
                                c.call_method1("fetchmany", (1,))?
                            };
                            assert_eq!(
                                row.get_item("i")?
                                    .call_method0(list)?
                                    .extract::<Vec<usize>>()?,
                                [i + 1]
                            );
                            assert_eq!(
                                row.get_item("b")?
                                    .call_method0(list)?
                                    .extract::<Vec<Vec<u8>>>()?,
                                [vec![b'x'; width]]
                            );
                        }
                        assert!(c.call_method0("fetchone")?.is_none());
                        assert!(owner.borrow(py).native.try_command().is_ok());
                        drop(c);
                        assert_eq!(pool.used(), base);
                        drop(owner);
                        writer.join().unwrap();
                    }
                }
            }
            Ok(())
        })
    }

    #[test]
    fn shared_page_tail_copy_is_atomic_and_releases_the_prefix() -> PyResult<()> {
        use sqlaero_core::{
            memory::{Pool, Scope},
            protocol::CapabilityFlags,
            result::text::{Receiver, Response},
            transport::deadline::TimeoutKind,
        };
        Python::initialize();
        Python::attach(|py| {
            const LIMIT: usize = 1 << 20;
            let scope = Scope::new(Pool::new(LIMIT), LIMIT).unwrap();
            let mut receiver = Receiver::new(
                CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                scope.clone(),
                false,
            )
            .unwrap();
            receiver.push(&[3]).unwrap();
            for name in b"abc" {
                receiver.push(&column(*name, 252)).unwrap();
            }
            let mut prefix = vec![0xfb, 0, 0xfc, 0, 16];
            prefix.resize(4101, b'x');
            receiver.push(&prefix).unwrap();
            receiver.push(&[0xfb, 0, 1, b'z']).unwrap();
            let Some(Response::Rows(batch)) = receiver.push(&[254, 0, 0, 2, 0, 0, 0]).unwrap()
            else {
                panic!("expected a complete batch")
            };
            assert!(batch.tail_shares_page());
            let (owner, _peer) = connected_pair_with_limit(py, LIMIT);
            let reader = Reader::with_format(
                owner.borrow(py).output_types().clone_ref(py),
                CursorFormat::Arrow,
            );
            let header = Header {
                columns: batch.columns.clone(),
                encoding: batch.encoding,
                metadata_status: batch.metadata_status,
            };
            let mut rows =
                reader.stream_header(py, header, Options::default(), OutputCodec::utf8())?;
            rows.push(batch.rows).unwrap();
            assert_eq!(rows.skip(1), 1);
            let layout = reader.layout(py)?;
            let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
            let check = |rows: &StreamRows| {
                let tail = rows.batches[rows.head]
                    .as_ref()
                    .unwrap()
                    .row(rows.front)
                    .unwrap();
                assert_eq!(tail[0].get(tail.bytes).unwrap(), None);
                assert_eq!(tail[1].get(tail.bytes).unwrap(), Some(&b""[..]));
                assert_eq!(tail[2].get(tail.bytes).unwrap(), Some(&b"z"[..]));
                assert_eq!((rows.position, rows.available), (1, 1));
            };
            let before = scope.used();
            let room =
                size_of::<Option<RowBatch>>() + size_of::<BatchCost>() + 3 * size_of::<Cell>();
            let hold = scope.charge(LIMIT - before - room).unwrap();
            assert!(matches!(
                Reader::compact_tail(py, &layout, &mut rows, &budget)?.1,
                Err(MemoryError::Result { .. })
            ));
            check(&rows);
            drop(hold);
            assert_eq!(scope.used(), before);
            Reader::compact_tail(py, &layout, &mut rows, &budget)?
                .1
                .unwrap();
            check(&rows);
            assert!(before - scope.used() >= 4096);
            Ok(())
        })
    }

    #[test]
    fn s4_frame_headroom_and_eviction() -> PyResult<()> {
        use sqlaero_core::{
            memory::{Pool, Scope},
            protocol::CapabilityFlags,
            result::text::{Receiver, Response},
            transport::deadline::TimeoutKind,
        };
        Python::initialize();
        Python::attach(|py| {
            const LIMIT: usize = 8 << 20;
            let scope = Scope::new(Pool::new(LIMIT), LIMIT).unwrap();
            let batch = |width: usize| {
                let mut receiver = Receiver::new(
                    CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                    scope.clone(),
                    false,
                )
                .unwrap();
                receiver.push(&[1]).unwrap();
                receiver.push(&column(b'x', 252)).unwrap();
                let mut packet = if width < 65536 {
                    vec![252, width as u8, (width >> 8) as u8]
                } else {
                    vec![253, 0, 0, (width >> 16) as u8]
                };
                packet.resize(packet.len() + width, b'x');
                receiver.push(&packet).unwrap();
                let Some(Response::Rows(result)) = receiver.push(b"\xfe\0\0\x02\0\0\0").unwrap()
                else {
                    panic!("expected BLOB row")
                };
                result.rows
            };
            let (owner, _peer) = connected_pair_with_limit(py, LIMIT);
            let reader = Reader::with_format(
                owner.borrow(py).output_types().clone_ref(py),
                CursorFormat::Arrow,
            );
            let first = batch(256 << 10);
            let header = Header {
                columns: first.columns.clone(),
                encoding: first.encoding,
                metadata_status: first.metadata_status,
            };
            let mut rows =
                reader.stream_header(py, header, Options::default(), OutputCodec::utf8())?;
            rows.push(first).unwrap();
            for width in [32765, 32764, 16382, 16381, 16381] {
                rows.push(batch(width)).unwrap();
            }
            let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
            CREDIT_SCANS.set(0);
            assert!(matches!(
                reader.prefix_credit(py, &mut rows, &budget, 10, false)?,
                PrefixCredit::Single(_)
            ));
            for (wire, staged_payload) in [
                (262148, 262148),
                (32768, 65534),
                (32767, 65534),
                (16385, 32770),
                (16384, 32768),
                (16384, 32768),
            ] {
                drop(reader.prefix_credit(py, &mut rows, &budget, 0, false)?);
                let StreamLayout::Columnar { peak, .. } = &rows.layout else {
                    unreachable!()
                };
                assert_eq!(peak.wire_bytes, wire);
                let credit = peak.credit;
                for compressed in [false, true] {
                    let needed = credit
                        + staged_payload
                        + usize::from(compressed) * 32768
                        + size_of::<RowBatch>()
                        + RowBatch::PAGE_SLOT_BYTES
                        + size_of::<Cell>();
                    for short in [0, 1] {
                        let before = scope.used();
                        let held = scope.charge(LIMIT - before - needed + short).unwrap();
                        let probe = reader.prefix_credit(py, &mut rows, &budget, 1, compressed)?;
                        assert!(matches!(
                            (short, probe),
                            (0, PrefixCredit::Single(_)) | (1, PrefixCredit::Pause(_))
                        ));
                        drop(held);
                    }
                }
                assert_eq!(rows.skip(1), 1);
            }
            assert_eq!(CREDIT_SCANS.get(), 6);
            Ok(())
        })
    }

    const DEFAULT_PACKET: usize = 64 << 20;

    #[test]
    fn r2_small_results_with_default_packet() -> PyResult<()> {
        use crate::connection::tests::connected_pair_with_limits;
        use sqlaero_core::memory::Scope;
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let mut failures = Vec::new();
            for limit in [
                32 << 10,
                256 << 10,
                512 << 10,
                1 << 20,
                16 << 20,
                63 << 20,
                256 << 20,
            ] {
                for cls in ["SSArrowCursor", "SSPandasCursor", "SSPolarsCursor"] {
                    if cls != "SSPolarsCursor" && crate::providers::skip_missing_pyarrow(py)? {
                        continue;
                    }
                    for method in ["fetchmany", "fetchall", "__next__"] {
                        let (owner, mut peer) =
                            connected_pair_with_limits(py, limit, 512 << 20, DEFAULT_PACKET);
                        let pool = &owner.borrow(py).native.result_pool;
                        let other = Scope::new(pool.clone(), 512 << 20).unwrap();
                        let _held = (limit == 256 << 20)
                            .then(|| other.charge((462 << 20) - pool.used()).unwrap());
                        let c = owner
                            .bind(py)
                            .call_method1("cursor", (module.getattr(cls)?,))?;
                        blob_wire(&mut peer, false, &[vec![b'A'], vec![b'B']]);
                        c.call_method1("execute", ("SELECT 1",))?;
                        let result = if method == "fetchmany" {
                            c.call_method1(method, (2,))
                        } else {
                            c.call_method0(method)
                        };
                        match result {
                            Ok(table) => {
                                assert_eq!(table.len()?, 2);
                                let col = table.get_item("x")?;
                                let data = col.call_method0(if cls == "SSArrowCursor" {
                                    "to_pylist"
                                } else {
                                    "to_list"
                                })?;
                                assert_eq!(data.extract::<Vec<Vec<u8>>>()?, [b"A", b"B"]);
                                assert!(c.call_method0("fetchone")?.is_none());
                                assert!(owner.borrow(py).native.try_command().is_ok());
                            }
                            Err(e) => failures.push(format!("{limit} {cls} {method}: {e}")),
                        }
                    }
                }
            }
            assert!(failures.is_empty(), "{failures:#?}");
            Ok(())
        })
    }

    #[test]
    fn r2_actual_batch_and_linear_credit_scans() -> PyResult<()> {
        use crate::connection::tests::connected_pair_with_limits;
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let mut failures = Vec::new();
            for (limit, collation, code) in [
                (256, 8u16, 15),
                (256, 54, 15),
                (256, 8, 254),
                (256, 54, 254),
                (128, 63, 252),
                (128, 45, 15),
                (16, 28, 15),
                (63, 51, 15),
                (1, 8, 15),
            ] {
                let (owner, mut peer) =
                    connected_pair_with_limits(py, limit << 20, 512 << 20, DEFAULT_PACKET);
                let c = owner
                    .bind(py)
                    .call_method1("cursor", (module.getattr("SSPolarsCursor")?,))?;
                let mut field = column(b'x', code);
                field[16..18].copy_from_slice(&collation.to_le_bytes());
                if code == 254 {
                    field[23..25].copy_from_slice(&0x800u16.to_le_bytes());
                    c.setattr("decode_set", true)?;
                }
                let value = if collation == 54 {
                    vec![0, b'A']
                } else {
                    vec![b'A']
                };
                field_wire(&mut peer, &field, &vec![value; 2000]);
                c.call_method1("execute", ("SELECT 1",))?;
                LARGEST_BATCH.set(0);
                CREDIT_SCANS.set(0);
                let start = std::time::Instant::now();
                let frame = c.call_method0("__next__")?;
                let batch = LARGEST_BATCH.get();
                let scans = CREDIT_SCANS.get();
                eprintln!(
                    "limit={limit} MiB collation={collation} code={code} batch={batch} scans={scans} elapsed={:?}",
                    start.elapsed()
                );
                assert_eq!(frame.len()?, 2000);
                if (limit >= 16 && batch != 1999) || scans > 2000 || (limit == 1 && scans != 2000) {
                    failures.push((limit, collation, code, batch, scans));
                }
                assert!(owner.borrow(py).native.try_command().is_ok());
            }
            assert!(failures.is_empty(), "{failures:?}");
            Ok(())
        })
    }

    #[test]
    fn r1_first_fetch_oom() -> PyResult<()> {
        Python::initialize();
        if Python::attach(crate::providers::skip_missing_pyarrow_na)? {
            return Ok(());
        }
        crate::in_fresh_process(["fetch"], |_| check_first_fetch_oom())
    }

    fn check_first_fetch_oom() -> PyResult<()> {
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let (owner, mut peer) = connected_pair_with_limit(py, 1 << 20);
            blob_wire(&mut peer, false, &[b"A".to_vec(), b"BB".to_vec()]);
            let c = owner
                .bind(py)
                .call_method1("cursor", (module.getattr("ArrowCursor")?,))?;
            c.call_method1("execute", ("SELECT 1",))?;
            let one = c.getattr("fetchone")?;
            let probe = crate::providers::AllocationProbe::new(py)?;
            let pool = &owner.borrow(py).native.result_pool;
            let base = pool.used();
            let (result, ignored) = probe.run(0, || one.call0())?;
            let error = result.unwrap_err();
            assert!(
                !ignored && error.is_instance_of::<pyo3::exceptions::PyMemoryError>(py),
                "{error:?}"
            );
            assert_eq!(base, pool.used());
            for expected in [b"A".as_slice(), b"BB"] {
                let table = one.call0()?;
                assert_eq!(
                    table
                        .get_item(0)?
                        .call_method0("to_pylist")?
                        .extract::<Vec<Vec<u8>>>()?,
                    [expected]
                );
                assert_eq!(base, pool.used());
            }
            assert!(!module.hasattr("_ArrowStreamExport")?);
            Ok(())
        })
    }

    #[test]
    fn r1_default_limits_preserve_large_native_reads() -> PyResult<()> {
        use sqlaero_core::{
            protocol::CapabilityFlags,
            result::text::{Receiver, Response},
            transport::deadline::TimeoutKind,
        };
        Python::initialize();
        Python::attach(|py| {
            let mut receiver = Receiver::isolated(
                CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                256 << 20,
            )
            .unwrap();
            for packet in [b"\x01".as_slice(), &column(b'x', 252), b"\x01A"] {
                receiver.push(packet).unwrap();
            }
            let Some(Response::Rows(batch)) = receiver.push(b"\xfe\0\0\x02\0\0\0").unwrap() else {
                panic!("expected BLOB row")
            };
            let (owner, _peer) = connected_pair_with_limit(py, 256 << 20);
            let reader = Reader::with_format(
                owner.borrow(py).output_types().clone_ref(py),
                CursorFormat::Polars,
            );
            let header = Header {
                columns: batch.columns.clone(),
                encoding: batch.encoding,
                metadata_status: batch.metadata_status,
            };
            let mut rows =
                reader.stream_header(py, header, Options::default(), OutputCodec::utf8())?;
            rows.push(batch.rows).unwrap();
            let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
            assert!(matches!(
                reader.prefix_credit(py, &mut rows, &budget, 9999, false)?,
                PrefixCredit::Batch(_, 9999)
            ));
            Ok(())
        })
    }

    #[test]
    fn r1_progress() -> PyResult<()> {
        progress(1024)
    }
    #[test]
    fn r2_default_packet_progress() -> PyResult<()> {
        progress(DEFAULT_PACKET)
    }
    fn progress(packet: usize) -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            for set in [false, true] {
                // Exercise both packet caps, both data types and all delivery
                // entries at small, half-range and large retry budgets.
                for (limit, n) in [
                    (12_000, 6),
                    (12_500, 6),
                    (12_000, 17),
                    (15_000, 17),
                    (18_000, 17),
                ] {
                    let values: Vec<Vec<u8>> = (0..n)
                        .map(|i| {
                            if set {
                                (0..if i == 0 { 1 } else { 64 })
                                    .map(|v| format!("m{v:02}"))
                                    .collect::<Vec<_>>()
                                    .join(",")
                                    .into_bytes()
                            } else {
                                vec![b'A' + i as u8; if i == 0 { 1 } else { 900 }]
                            }
                        })
                        .collect();
                    for entry in ["one", "fetchall", "fetchmany", "__next__"] {
                        let (owner, mut peer) =
                            crate::connection::tests::connected_pair_with_limits(
                                py, limit, limit, packet,
                            );
                        let c = owner
                            .bind(py)
                            .call_method1("cursor", (module.getattr("SSPolarsCursor")?,))?;
                        c.setattr("decode_set", set)?;
                        blob_wire(&mut peer, set, &values);
                        c.call_method1("execute", ("SELECT 1",))?;
                        if entry != "one" {
                            let result = if entry == "fetchmany" {
                                c.call_method1(entry, (n,))
                            } else {
                                c.call_method0(entry)
                            };
                            let err = result.unwrap_err();
                            assert_eq!(
                                err.value(py).getattr("code")?.extract::<u32>()?,
                                ClientErrorCode::ResourceLimit as u32
                            );
                        }
                        for (i, expected) in values.iter().enumerate() {
                            let row = c.call_method0("fetchone").unwrap_or_else(|e| {
                                panic!("{entry} set={set} {limit} row={i}: {e}")
                            });
                            let value = row.call_method0("item")?;
                            if set {
                                let items =
                                    value.call_method0("to_list")?.extract::<Vec<String>>()?;
                                assert_eq!(items.join(",").as_bytes(), expected);
                            } else {
                                assert_eq!(&value.extract::<Vec<u8>>()?, expected);
                            }
                        }
                        assert!(c.call_method0("fetchone")?.is_none());
                        assert!(owner.borrow(py).native.try_command().is_ok());
                        let mut sent = [0; 13];
                        peer.read_exact(&mut sent).unwrap();
                        assert_eq!(&sent[4..], b"\x03SELECT 1");
                        peer.set_nonblocking(true).unwrap();
                        assert_eq!(
                            peer.read(&mut [0; 1]).unwrap_err().kind(),
                            std::io::ErrorKind::WouldBlock
                        );
                    }
                }
            }
            Ok(())
        })
    }
    #[test]
    fn r2_partial_retry_and_queue_growth() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            // Locate the first admissible single B on this ABI, separately
            // from the queued-prefix operation being checked below.
            let fits_alone = |limit| -> PyResult<bool> {
                let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                    py,
                    limit,
                    limit,
                    DEFAULT_PACKET,
                );
                let c = owner
                    .bind(py)
                    .call_method1("cursor", (module.getattr("SSPolarsCursor")?,))?;
                blob_wire(&mut peer, false, &[vec![b'B'; 900]]);
                c.call_method1("execute", ("SELECT 1",))?;
                let result = c.call_method0("fetchone");
                if let Err(error) = &result {
                    assert_eq!(
                        error.value(py).getattr("code")?.extract::<u32>()?,
                        ClientErrorCode::ResourceLimit as u32
                    );
                    assert!(owner.borrow(py).native.is_closed());
                }
                Ok(result.is_ok())
            };
            let mut low = 10_500;
            let mut high = 12_000;
            assert!(!fits_alone(low)? && fits_alone(high)?);
            while high - low > 1 {
                let mid = (low + high) / 2;
                if fits_alone(mid)? {
                    high = mid;
                } else {
                    low = mid;
                }
            }
            for limit in [10_500, high - 1, high, high + 1, 12_000, 15_000, 18_000] {
                let fits = fits_alone(limit)?;
                assert_eq!(fits, limit >= high);
                for small in [1, 4, 7, 8, 9, 17, 33] {
                    let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                        py,
                        limit,
                        limit,
                        DEFAULT_PACKET,
                    );
                    let c = owner
                        .bind(py)
                        .call_method1("cursor", (module.getattr("SSPolarsCursor")?,))?;
                    let mut values = vec![vec![b'A']; small];
                    values.extend(vec![vec![b'B'; 900]; 5]);
                    blob_wire(&mut peer, false, &values);
                    c.call_method1("execute", ("SELECT 1",))?;
                    let err = c.call_method0("fetchall").unwrap_err();
                    assert_eq!(
                        err.value(py).getattr("code")?.extract::<u32>()?,
                        ClientErrorCode::ResourceLimit as u32
                    );
                    assert!(
                        !owner.borrow(py).native.is_closed(),
                        "lost prefix limit={limit} small={small}"
                    );
                    for _ in 0..small {
                        let value = c
                            .call_method0("fetchone")?
                            .call_method0("item")?
                            .extract::<Vec<u8>>()?;
                        assert_eq!(value, b"A");
                    }
                    if fits {
                        for _ in 0..5 {
                            let value = c
                                .call_method0("fetchone")?
                                .call_method0("item")?
                                .extract::<Vec<u8>>()?;
                            assert_eq!(value, vec![b'B'; 900]);
                        }
                        assert!(c.call_method0("fetchone")?.is_none());
                        assert!(owner.borrow(py).native.try_command().is_ok());
                    } else {
                        let error = c.call_method0("fetchone").unwrap_err();
                        assert_eq!(
                            error.value(py).getattr("code")?.extract::<u32>()?,
                            ClientErrorCode::ResourceLimit as u32
                        );
                        assert!(
                            owner.borrow(py).native.is_closed(),
                            "limit={limit} small={small}"
                        );
                    }
                }
            }
            Ok(())
        })
    }
    #[test]
    fn r1_ss_traceback_pressure_is_recoverable() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            for packet in [1024, DEFAULT_PACKET] {
                for (metadata, limit) in [(false, 12000), (true, 12512)] {
                    let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                        py, limit, limit, packet,
                    );
                    blob_wire(&mut peer, false, &[vec![b'A'], vec![b'B'; 900]]);
                    let globals = PyDict::new(py);
                    globals.set_item("metadata", metadata)?;
                    globals.set_item("conn", owner.bind(py))?;
                    globals.set_item("cls", py.get_type::<SSArrowCursor>())?;
                    py.run(
                        cr#"
import pyarrow as pa, gc
real=pa.RecordBatchReader
class Reader:
    calls=0
    @classmethod
    def from_stream(cls,export):
        self=cls()
        self.reader=real.from_stream(export)
        return self
    def read_all(self):
        table=self.reader.read_all()
        Reader.calls+=1
        if Reader.calls==2:
            raise ValueError("keep B charged")
        return table
pa.RecordBatchReader=Reader
try:
    c=conn.cursor(cls)
    c.execute('SELECT 1')
finally:
    pa.RecordBatchReader=real
if metadata: assert c.description and c.columns[0] is not None
assert c.fetchone()[0].to_pylist()==[b'A']
try: c.fetchone()
except ValueError as e:
    saved=e
else: raise AssertionError()
for _ in range(2):
    try: c.fetchone()
    except Exception as e:
        assert e.code==65538 and not conn.closed,repr(e)
    else: raise AssertionError()
del saved
gc.collect()
assert c.fetchone()[0].to_pylist()==[b'B'*900]
assert c.fetchone() is None
"#,
                        Some(&globals),
                        None,
                    )?;
                    assert!(owner.borrow(py).native.try_command().is_ok());
                }
            }
            Ok(())
        })
    }

    #[test]
    fn traceback_pressure_after_scroll() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                py,
                42_000,
                100_000,
                DEFAULT_PACKET,
            );
            blob_wire(
                &mut peer,
                false,
                &[vec![b'A'], vec![b'B'; 12_000], vec![b'C'; 15_000]],
            );
            let globals = PyDict::new(py);
            globals.set_item("conn", owner.bind(py))?;
            globals.set_item("cls", py.get_type::<SSArrowCursor>())?;
            py.run(
                cr#"
import gc, pyarrow as pa
real = pa.RecordBatchReader
class Reader:
    @classmethod
    def from_stream(cls, export):
        self = cls()
        self.reader = real.from_stream(export)
        return self
    def read_all(self):
        table = self.reader.read_all()
        if table[0].to_pylist() == [b'B' * 12000]:
            raise ValueError("keep B charged")
        return table
pa.RecordBatchReader = Reader
try:
    c = conn.cursor(cls)
    c.execute('SELECT 1')
finally:
    pa.RecordBatchReader = real
assert c.fetchone()[0].to_pylist() == [b'A']
try: c.fetchone()
except ValueError as e:
    assert e.args == ("keep B charged",)
    saved = e
else: raise AssertionError()
c.scroll(1)
"#,
                Some(&globals),
                None,
            )?;
            let c = globals.get_item("c")?.unwrap();
            assert_pause(py, c.call_method0("fetchone").unwrap_err())?;
            assert!(!owner.borrow(py).native.is_closed());
            py.run(
                c"del saved; gc.collect(); assert c.fetchone()[0].to_pylist() == [b'C' * 15000]",
                Some(&globals),
                None,
            )?;
            assert!(c.call_method0("fetchone")?.is_none());
            assert!(owner.borrow(py).native.try_command().is_ok());
            Ok(())
        })
    }

    #[test]
    fn empty_queue_retires_on_current_row_receive_limit() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            for class in [py.get_type::<SSCursor>(), py.get_type::<SSPolarsCursor>()] {
                let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                    py,
                    24_000,
                    100_000,
                    DEFAULT_PACKET,
                );
                // One 15,003-byte message fits in a framing block. Its RowBatch
                // copy cannot coexist with it even after the first row drains.
                blob_wire(&mut peer, false, &[vec![b'A'], vec![b'B'; 15_000]]);
                let c = owner.bind(py).call_method1("cursor", (class,))?;
                c.call_method1("execute", ("SELECT 1",))?;
                c.getattr("description")?;
                c.getattr("columns")?.get_item(0)?;
                assert_eq!(c.call_method0("fetchone")?.len()?, 1);
                assert!(!owner.borrow(py).native.is_closed());

                let first = c.call_method0("fetchone").unwrap_err();
                let notes = first
                    .value(py)
                    .getattr("__notes__")?
                    .extract::<Vec<String>>()?;
                assert!(
                    notes
                        .iter()
                        .any(|note| note.contains("minimum current row")),
                    "{notes:?}"
                );
                assert!(owner.borrow(py).native.is_closed());
                for error in std::iter::once(first).chain(
                    ["fetchone", "fetchmany", "fetchall", "nextset"]
                        .map(|method| c.call_method0(method).unwrap_err()),
                ) {
                    assert!(error.is_instance_of::<errors::OperationalError>(py));
                    assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65538);
                    assert_eq!(
                        error
                            .value(py)
                            .getattr("__notes__")?
                            .extract::<Vec<String>>()?,
                        notes
                    );
                }
            }
            Ok(())
        })
    }

    #[test]
    fn local_timeout_prefix_credit() -> PyResult<()> {
        local_timeout(3)
    }

    #[test]
    fn local_timeout_stream_read() -> PyResult<()> {
        local_timeout(2)
    }

    fn local_timeout(request: usize) -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            crate::_sqlaero(&PyModule::new(py, "timeout_native")?)?;
            let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                py,
                1_000_000,
                1_000_000,
                DEFAULT_PACKET,
            );
            blob_wire(&mut peer, false, &[vec![b'A'], vec![b'B'], vec![b'C']]);
            let globals = PyDict::new(py);
            globals.set_item("conn", owner.bind(py))?;
            globals.set_item("cls", py.get_type::<SSArrowCursor>())?;
            py.run(
                cr#"
import pyarrow as pa
real = pa.RecordBatchReader
class Reader:
    @classmethod
    def from_stream(cls, export):
        raise ValueError("retain two rows")
pa.RecordBatchReader = Reader
try:
    c = conn.cursor(cls)
    c.execute('SELECT 1')
finally:
    pa.RecordBatchReader = real
try: c.fetchmany(2)
except ValueError as e: assert e.args == ("retain two rows",)
else: raise AssertionError()
assert not conn.closed
"#,
                Some(&globals),
                None,
            )?;
            let c = globals.get_item("c")?.unwrap();
            c.cast::<SSArrowCursor>()?.get().expire_stream_budget(py)?;
            // Two cached rows bypass credit. Asking for three scans the unmeasured second row.
            CREDIT_SCANS.set(0);
            let first = c.call_method1("fetchmany", (request,)).unwrap_err();
            assert_eq!(CREDIT_SCANS.get(), usize::from(request == 3));
            assert!(owner.borrow(py).native.is_closed());
            let notes = |error: &PyErr| -> PyResult<Vec<String>> {
                let value = error.value(py);
                if value.hasattr("__notes__")? {
                    value.getattr("__notes__")?.extract()
                } else {
                    Ok(Vec::new())
                }
            };
            let original = notes(&first)?;
            let check = |name: &str, error: PyErr| -> PyResult<()> {
                assert_eq!(
                    error.value(py).getattr("code")?.extract::<u32>()?,
                    65544,
                    "{name}: {error:?}"
                );
                assert!(error.is_instance_of::<errors::OperationalTimeoutError>(py));
                assert_eq!(notes(&error)?, original);
                assert_eq!(
                    error
                        .value(py)
                        .getattr("error_info")?
                        .getattr("stage")?
                        .extract::<String>()?,
                    format!("cursor.{name}")
                );
                Ok(())
            };
            check("fetchmany", first)?;
            for name in [
                "fetchone",
                "fetchmany",
                "fetchall",
                "__next__",
                "nextset",
                "nextset",
            ] {
                check(name, c.call_method0(name).unwrap_err())?;
            }
            check("scroll", c.call_method1("scroll", (1,)).unwrap_err())?;
            Ok(())
        })
    }

    #[test]
    fn r1_later_hard_limit() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            for packet in [1024, DEFAULT_PACKET] {
                let (owner, mut peer) =
                    crate::connection::tests::connected_pair_with_limits(py, 10500, 10500, packet);
                blob_wire(&mut peer, false, &[vec![b'A'], vec![b'B'; 900]]);
                let c = owner
                    .bind(py)
                    .call_method1("cursor", (py.get_type::<SSPolarsCursor>(),))?;
                c.call_method1("execute", ("SELECT 1",))?;
                assert_eq!(c.call_method0("fetchone")?.len()?, 1);
                let err = c.call_method0("fetchone").unwrap_err();
                assert_eq!(
                    err.value(py).getattr("code")?.extract::<u32>()?,
                    ClientErrorCode::ResourceLimit as u32
                );
                assert!(owner.borrow(py).native.is_closed());
            }
            Ok(())
        })
    }

    #[test]
    fn transaction_copies_enter_time_options_and_overrides_streaming() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let (owner, mut peer) = connected_pair_with_limit(py, 1 << 20);
            let globals = PyDict::new(py);
            globals.set_item("conn", owner.bind(py))?;
            globals.set_item("cls", py.get_type::<SSPolarsCursor>())?;
            // START TRANSACTION and COMMIT confirmations.
            peer.write_all(b"\x07\0\0\x01\0\0\0\x03\0\0\0\x07\0\0\x01\0\0\0\x02\0\0\0")
                .unwrap();
            py.run(
                cr#"
import polars as pl
tx=conn.transaction(pl.DataFrame,streaming=True,prepared=True)
conn.decode_geometry=True
with tx as c:
    assert type(c) is cls and c.prepared and c.decode_geometry
    conn.decode_geometry=False
    assert c.decode_geometry
assert c.closed
"#,
                Some(&globals),
                None,
            )
        })
    }

    #[test]
    fn vector_and_geometry_row_execution_freezes_decoders() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            for enabled in [false, true] {
                let (owner, mut peer) = connected_pair_with_limit(py, 1 << 20);
                let mut geometry = vec![25, 0, 0, 0, 0, 1, 1, 0, 0, 0];
                geometry.extend_from_slice(&[0; 16]);
                let mut seq = 1;
                for (name, code, row, flags) in [
                    (b'v', 242, b"\x04\0\0\x80\x3f".as_slice(), 10),
                    (b'g', 255, geometry.as_slice(), 2),
                ] {
                    let field = column(name, code);
                    for packet in [
                        b"\x01".as_slice(),
                        &field,
                        b"\xfe\0\0\x02\0",
                        row,
                        &[254, 0, 0, flags, 0],
                    ] {
                        peer.write_all(&[packet.len() as u8, 0, 0, seq]).unwrap();
                        peer.write_all(packet).unwrap();
                        seq += 1;
                    }
                }
                let globals = PyDict::new(py);
                globals.set_item("conn", owner.bind(py))?;
                globals.set_item("enabled", enabled)?;
                py.run(cr#"
import sys, numpy as np
conn.decode_vector=conn.decode_geometry=enabled
c=conn.cursor(dict)
c.execute('SELECT 1')
c.decode_vector=c.decode_geometry=not enabled
sys.modules['numpy']=None
try:
    v=c.fetchone()['v']
    assert c.nextset()
    g=c.fetchone()['g']
finally:
    sys.modules['numpy']=np
if enabled:
    assert type(v) is np.ndarray and not v.flags.writeable and v.dtype==np.dtype('float32') and v.tolist()==[1.]
    assert g.geometry_type=='Point' and g.coordinates==(0.,0.) and g.srid==0
else:
    assert v==bytes([0,0,128,63]) and type(g) is bytes and len(g)==25
"#,Some(&globals),None)?;
            }
            Ok(())
        })
    }
    #[test]
    fn reader_handover_survives_python_traceback() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            let (owner, mut peer) = connected_pair_with_limit(py, 1 << 20);
            let globals = PyDict::new(py);
            globals.set_item("conn", owner.bind(py))?;
            globals.set_item("cls", py.get_type::<ArrowCursor>())?;
            packets(&mut peer, &[(b'x', 4)]);
            py.run(
                cr#"
import pyarrow as pa, gc
real=pa.RecordBatchReader
class Reader:
    interrupt=True
    @classmethod
    def from_stream(cls,export):
        self=cls()
        self.reader=real.from_stream(export)
        return self
    def read_all(self):
        table=self.reader.read_all()
        if Reader.interrupt:
            Reader.interrupt=False
            raise KeyboardInterrupt('preserve this exception')
        return table
pa.RecordBatchReader=Reader
try:
    c=conn.cursor(cls)
    c.execute('SELECT 1')
finally:
    pa.RecordBatchReader=real
"#,
                Some(&globals),
                None,
            )?;
            let conn = owner.borrow(py);
            let pool = &conn.native.result_pool;
            let base = pool.used();
            py.run(
                cr#"
try: c.fetchall()
except KeyboardInterrupt as e:
    assert e.args==('preserve this exception',)
    saved=e
else: raise AssertionError()
"#,
                Some(&globals),
                None,
            )?;
            assert!(pool.used() > base);
            py.run(c"del saved; gc.collect()", Some(&globals), None)?;
            assert_eq!(pool.used(), base);
            py.run(c"held=c.fetchall(); assert held[0].to_pylist()==[1,2,3,4] and c.fetchone() is None",Some(&globals),None)?;
            assert_eq!(pool.used(), base);
            Ok(())
        })
    }

    #[test]
    fn ss_prefix_remains_fetchable_when_large_packet_pauses() -> PyResult<()> {
        use sqlaero_core::memory::Scope;
        Python::initialize();
        Python::attach(|py| {
            for packet in [1024, DEFAULT_PACKET] {
                let limit = 1 << 20;
                let (owner, mut peer) =
                    crate::connection::tests::connected_pair_with_limits(py, limit, limit, packet);
                let conn = owner.borrow(py);
                let pool = &conn.native.result_pool;
                let other = Scope::new(pool.clone(), limit).unwrap();
                let c = owner
                    .bind(py)
                    .call_method1("cursor", (py.get_type::<SSPolarsCursor>(),))?;
                let mut large = vec![252, 132, 3];
                large.resize(903, b'v');
                let wire:&[&[u8]]=&[b"\x01",b"\x03def\x02db\x01t\x01t\x01x\x01x\x0c?\x00\xff\x00\x00\x00\xfc\x00\x00\x00\x00\x00",b"\xfe\0\0\x02\0",b"\x01x",&large,b"\xfe\0\0\x02\0"];
                for (i, payload) in wire.iter().enumerate() {
                    let mut header = (payload.len() as u32).to_le_bytes();
                    header[3] = (i + 1) as u8;
                    peer.write_all(&header).unwrap();
                    peer.write_all(payload).unwrap();
                }
                c.call_method1("execute", ("SELECT 1",))?;
                // Leave space for one batch, its exact Polars delivery, and
                // the complete second message, but not its raw batch copy.
                let room = 8 * size_of::<Option<RowBatch>>()
                    + size_of::<RowBatch>()
                    + RowBatch::staging_bytes(1, 2)
                    + size_of::<RowSlice<'_>>()
                    + 5120
                    + 9
                    + 16
                    + 1200;
                let pressure = other.charge(limit - pool.used() - room).unwrap();
                let e = c.call_method0("fetchall").unwrap_err();
                assert_eq!(
                    e.value(py).getattr("code")?.extract::<u32>()?,
                    ClientErrorCode::ResourceLimit as u32
                );
                assert!(!conn.native.is_closed(), "{e:?}");
                let notes = e.value(py).getattr("__notes__")?.extract::<Vec<String>>()?;
                assert!(
                    notes
                        .iter()
                        .any(|note| note.contains("preserved the native streaming response")),
                    "{notes:?}"
                );
                let first = c.call_method0("fetchone")?;
                assert_eq!(first.call_method0("item")?.extract::<Vec<u8>>()?, b"x");
                drop(pressure);
                let second = c.call_method0("fetchall")?;
                assert_eq!(
                    second.call_method0("item")?.extract::<Vec<u8>>()?,
                    vec![b'v'; 900]
                );
                assert!(c.call_method0("fetchone")?.is_none());
            }
            Ok(())
        })
    }

    #[test]
    fn ss_zero_fetch_needs_only_header_and_bad_headers_retire_unread_wire() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            for invalid in [false, true] {
                let (owner, mut peer) = connected_pair_with_limit(py, 1 << 20);
                let c = owner
                    .bind(py)
                    .call_method1("cursor", (py.get_type::<SSArrowCursor>(),))?;
                let field = column(if invalid { 0 } else { b'x' }, 3);
                for (seq, data) in [b"\x01".as_slice(), &field, b"\xfe\0\0\x02\0"]
                    .iter()
                    .enumerate()
                {
                    peer.write_all(&[data.len() as u8, 0, 0, seq as u8 + 1])
                        .unwrap();
                    peer.write_all(data).unwrap();
                }
                let result = c.call_method1("execute", ("SELECT 1",));
                if invalid {
                    assert_eq!(
                        result
                            .unwrap_err()
                            .value(py)
                            .getattr("code")?
                            .extract::<u32>()?,
                        ClientErrorCode::DecodeContent as u32
                    );
                    assert!(owner.borrow(py).native.is_closed());
                } else {
                    result?;
                    let empty = c.call_method1("fetchmany", (0,))?;
                    assert_eq!(empty.len()?, 0);
                    assert_eq!(
                        empty.getattr("column_names")?.extract::<Vec<String>>()?,
                        ["x"]
                    );
                    peer.write_all(b"\x02\0\0\x04\x017\x05\0\0\x05\xfe\0\0\x02\0")
                        .unwrap();
                    assert_eq!(c.call_method0("fetchall")?.len()?, 1);
                }
            }
            Ok(())
        })
    }

    fn assert_retired(py: Python<'_>, c: &Bound<'_, PyAny>, first: PyErr) -> PyResult<()> {
        let notes = first
            .value(py)
            .getattr("__notes__")?
            .extract::<Vec<String>>()?;
        assert!(
            notes
                .iter()
                .any(|note| note.contains("unfinished Connection was retired"))
        );
        for error in std::iter::once(first).chain(
            ["fetchone", "fetchmany", "fetchall"].map(|method| c.call_method0(method).unwrap_err()),
        ) {
            assert!(
                error.is_instance_of::<errors::OperationalError>(py),
                "{error:?}"
            );
            assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65538);
            assert_eq!(
                error
                    .value(py)
                    .getattr("__notes__")?
                    .extract::<Vec<String>>()?,
                notes
            );
        }
        Ok(())
    }

    fn assert_pause(py: Python<'_>, error: PyErr) -> PyResult<()> {
        assert!(error.is_instance_of::<errors::OperationalError>(py));
        assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65538);
        Ok(())
    }

    fn next_text(c: &Bound<'_, PyAny>) -> PyResult<String> {
        c.call_method0("fetchone")?
            .get_item(0)?
            .get_item(0)?
            .call_method0("as_py")?
            .extract()
    }

    fn arrow_scope(
        py: Python<'_>,
        cursor: &Bound<'_, PyAny>,
    ) -> PyResult<Arc<sqlaero_core::memory::Scope>> {
        let layout = cursor
            .cast::<SSArrowCursor>()?
            .borrow()
            .test_reader()
            .layout(py)?;
        Ok(Arc::clone(&layout.scope))
    }

    #[test]
    fn r2_tail_segmented_single() -> PyResult<()> {
        segmented_tail(false)
    }

    #[test]
    fn r2_tail_segmented_receive() -> PyResult<()> {
        segmented_tail(true)
    }

    fn segmented_tail(receive: bool) -> PyResult<()> {
        const LIMIT: usize = 8 << 20;
        const WINDOW: usize = 256 << 10;
        const EMPTY: usize = 17_000;
        const TAIL: usize = 820 << 10;
        const NEXT: usize = 4 * WINDOW - 4;

        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                py,
                LIMIT,
                LIMIT,
                DEFAULT_PACKET,
            );
            let pool = owner.borrow(py).native.result_pool.clone();
            let c = owner
                .bind(py)
                .call_method1("cursor", (py.get_type::<SSArrowCursor>(),))?;
            // The Latin-1 tail crosses the query quantum. Its UTF-8 expansion
            // with the empty-row offsets exceeds the initial delivery budget.
            // Keep the following frame unread until after tail compaction.
            let sender = std::thread::spawn(move || {
                let mut header = [0; 4];
                peer.read_exact(&mut header).unwrap();
                assert_eq!(header[3], 0);
                let mut query = vec![0; u32::from_le_bytes(header) as usize];
                peer.read_exact(&mut query).unwrap();
                assert_eq!(query, b"\x03SELECT x FROM t");

                let mut field = column(b'x', 252);
                field[16..18].copy_from_slice(&8u16.to_le_bytes());
                field[18..22].copy_from_slice(&2_000_000u32.to_le_bytes());
                let mut values = vec![vec![b'a']];
                values.resize(EMPTY + 1, Vec::new());
                values.push(vec![0xe9; TAIL]);
                values.push(vec![b'c'; NEXT]);
                field_wire(&mut peer, &field, &values);
                peer
            });

            LARGEST_BATCH.set(0);
            c.call_method1("execute", ("SELECT x FROM t",))?;
            let scope = arrow_scope(py, &c)?;
            let wire_pressure = scope
                .charge(LIMIT - pool.used() - (10 * WINDOW + WINDOW / 4))
                .unwrap();
            let pause = c.call_method1("fetchmany", (EMPTY + 2,)).unwrap_err();
            assert_eq!(LARGEST_BATCH.get(), EMPTY + 1);
            assert_pause(py, pause)?;
            assert!(!owner.borrow(py).native.is_closed());
            c.call_method1("scroll", (EMPTY + 1,))?;

            // Releasing the preceding pages must fund the Latin-1 expansion.
            // The dedicated tail needs no second payload allocation.
            let pressure = scope
                .charge(LIMIT - pool.used() - (2 * TAIL - 65536))
                .unwrap();
            let before = pool.used();
            if receive {
                assert_pause(py, c.call_method1("fetchmany", (2,)).unwrap_err())?;
                assert!(before - pool.used() >= EMPTY * size_of::<Cell>());
                assert!(!owner.borrow(py).native.is_closed());
                assert_pause(py, c.call_method1("fetchmany", (2,)).unwrap_err())?;
                drop(pressure);
                assert_eq!(next_text(&c)?, "é".repeat(TAIL));
            } else {
                assert_eq!(next_text(&c)?, "é".repeat(TAIL));
                assert!(before - pool.used() >= EMPTY * size_of::<Cell>());
                drop(pressure);
            }
            assert!(!owner.borrow(py).native.is_closed());
            drop(wire_pressure);
            assert_eq!(next_text(&c)?, "c".repeat(NEXT));
            let _peer = sender.join().unwrap();
            assert!(c.call_method0("fetchone")?.is_none());
            assert!(owner.borrow(py).native.try_command().is_ok());
            Ok(())
        })
    }

    #[test]
    fn r2_tail_receive_result() -> PyResult<()> {
        latin1_tail(
            2380 * 1024,
            200 * 1024,
            768 * 1024,
            false,
            Some((100_000, 0)),
        )
    }

    #[test]
    fn r2_tail_receive_total() -> PyResult<()> {
        latin1_tail(
            2380 * 1024,
            200 * 1024,
            768 * 1024,
            false,
            Some((32_000, 45_000)),
        )
    }

    #[test]
    fn ss_compacts_shared_latin1_tail() -> PyResult<()> {
        latin1_tail(2380 * 1024, 200 * 1024, 768 * 1024, false, None)
    }

    #[test]
    fn ss_retires_impossible_shared_latin1_tail() -> PyResult<()> {
        latin1_tail(4_200_000, 1, 1_500_000, true, None)
    }

    fn latin1_tail(
        limit: usize,
        second: usize,
        tail: usize,
        retire: bool,
        receive: Option<(usize, usize)>,
    ) -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            let (owner, mut peer) = crate::connection::tests::connected_pair_with_limits(
                py,
                limit,
                limit,
                DEFAULT_PACKET,
            );
            let pool = owner.borrow(py).native.result_pool.clone();
            let baseline = pool.used();
            let c = owner
                .bind(py)
                .call_method1("cursor", (py.get_type::<SSArrowCursor>(),))?;
            let sender = std::thread::spawn(move || {
                let mut field = column(b'x', 252);
                field[16..18].copy_from_slice(&8u16.to_le_bytes());
                field[18..22].copy_from_slice(&2_000_000u32.to_le_bytes());
                let mut values = vec![vec![b'a'], vec![b'b'; second], vec![0xe9; tail]];
                if retire {
                    values.push(vec![b'd']);
                } else if let Some((width, _)) = receive {
                    values.push(vec![b'c'; width]);
                }
                field_wire(&mut peer, &field, &values);
                peer
            });
            LARGEST_BATCH.set(0);
            c.call_method1("execute", ("SELECT 1",))?;
            let pause = c.call_method1("fetchmany", (3,)).unwrap_err();
            let _peer = sender.join().unwrap();
            assert_eq!(LARGEST_BATCH.get(), 2);
            assert_eq!(pause.value(py).getattr("code")?.extract::<u32>()?, 65538);
            assert!(!owner.borrow(py).native.is_closed());
            let value = || next_text(&c);
            assert_eq!(value()?, "a");
            assert_eq!(value()?, "b".repeat(second));
            if retire {
                let error = c.call_method0("fetchone").unwrap_err();
                assert!(owner.borrow(py).native.is_closed(), "{error:?}");
                assert_retired(py, &c, error)?;
            } else {
                if let Some((width, hold)) = receive {
                    let other = (hold != 0)
                        .then(|| sqlaero_core::memory::Scope::new(pool.clone(), limit).unwrap());
                    let pressure = other.as_ref().map(|scope| scope.charge(hold).unwrap());
                    assert_pause(py, c.call_method0("fetchall").unwrap_err())?;
                    assert!(!owner.borrow(py).native.is_closed());
                    drop(pressure);
                    drop(other);
                    assert_eq!(value()?, "é".repeat(tail));
                    assert_eq!(value()?, "c".repeat(width));
                } else {
                    // First block queue replacement, then allow the dedicated page to move.
                    let other = sqlaero_core::memory::Scope::new(pool.clone(), limit).unwrap();
                    let pressure = other.charge(limit - pool.used() - 1024).unwrap();
                    let extra = other.charge(1024).unwrap();
                    let used = pool.used();
                    assert_pause(py, c.call_method0("fetchone").unwrap_err())?;
                    assert_eq!(pool.used(), used);
                    drop(extra);
                    let before = pool.used();
                    assert_pause(py, c.call_method0("fetchone").unwrap_err())?;
                    let compacted = pool.used();
                    assert!(before - compacted >= second);
                    assert_pause(py, c.call_method0("fetchone").unwrap_err())?;
                    assert_eq!(pool.used(), compacted);
                    assert!(!owner.borrow(py).native.is_closed());
                    drop(pressure);
                    drop(other);
                    assert_eq!(value()?, "é".repeat(tail));
                }
                assert!(c.call_method0("fetchone")?.is_none());
                assert!(owner.borrow(py).native.try_command().is_ok());
                drop(c);
                assert_eq!(pool.used(), baseline);
            }
            Ok(())
        })
    }

    #[test]
    fn only_unfinished_single_row_hard_limit_retires_wire() -> PyResult<()> {
        check_single_row_limit(&[(false, false), (true, true), (true, false)], false)
    }

    #[test]
    fn tight_single_row_limit_without_metadata() -> PyResult<()> {
        check_single_row_limit(&[(true, false)], true)
    }

    #[test]
    fn tight_single_row_limit_with_metadata() -> PyResult<()> {
        check_single_row_limit(&[(true, true)], true)
    }

    fn check_single_row_limit(cases: &[(bool, bool)], tight: bool) -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            if crate::providers::skip_missing_pyarrow_na(py)? {
                return Ok(());
            }
            let limit = 6000;
            for &(streaming, metadata) in cases {
                let (owner, mut peer) = connected_pair_with_limit(py, limit);
                let class = if streaming {
                    py.get_type::<SSArrowCursor>()
                } else {
                    py.get_type::<ArrowCursor>()
                };
                let c = owner.bind(py).call_method1("cursor", (class,))?;
                packets(&mut peer, &[(b'x', 1)]);
                c.call_method1("execute", ("SELECT 1",))?;
                if metadata {
                    c.getattr("description")?;
                    c.getattr("columns")?.get_item(0)?;
                }
                let _pressure = if tight {
                    let pool = owner.borrow(py).native.result_pool.clone();
                    let scope = arrow_scope(py, &c)?;
                    // Leave eight bytes after the queue and the retained page.
                    let queue = 8 * (size_of::<Option<RowBatch>>() + size_of::<BatchCost>());
                    let row = size_of::<RowBatch>() + RowBatch::staging_bytes(1, 2);
                    Some(scope.charge(limit - pool.used() - queue - row - 8).unwrap())
                } else {
                    None
                };
                let e = c.call_method0("fetchone").unwrap_err();
                assert_eq!(
                    e.value(py).getattr("code")?.extract::<u32>()?,
                    ClientErrorCode::ResourceLimit as u32
                );
                assert_eq!(
                    owner.borrow(py).native.is_closed(),
                    streaming,
                    "limit={limit}, metadata={metadata}, {e}"
                );
                if streaming {
                    assert_retired(py, &c, e)?;
                }
            }
            Ok(())
        })
    }

    #[test]
    fn native_cursor_matrix_and_options() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let (owner, _peer) = connected_pair_with_limit(py, 1 << 20);
            let globals = PyDict::new(py);
            globals.set_item("conn", owner.bind(py))?;
            let module = PyModule::new(py, "test_native")?;
            crate::_sqlaero(&module)?;
            globals.set_item("m", module)?;
            globals.set_item("skip_arrow", crate::providers::skip_missing_pyarrow(py)?)?;
            py.run(cr#"
import pandas as pd, polars as pl
selectors = [('',tuple),('Dict',dict),('Pandas',pd.DataFrame),('Polars',pl.DataFrame)]
invalid = [pd.DataFrame(),pl.DataFrame(),type('Child',(pd.DataFrame,),{}),type('DataFrame',(),{})]
if not skip_arrow:
    import pyarrow as pa
    selectors.append(('Arrow',pa.Table))
    invalid.append(pa.table({}))
assert m.Geometry and not hasattr(m, '_ArrowStreamExport')
assert not conn.decode_geometry and not conn.decode_vector
conn.decode_geometry = conn.decode_vector = True
for prefix, selector in selectors:
    classes = [getattr(m, ss+prefix+'Cursor') for ss in ('','SS')]
    for choice in [selector,*classes]:
        for ss in [None,False,True]:
            for prepared in [False,True]:
                c = conn.cursor(choice,streaming=ss,prepared=prepared)
                assert type(c) is classes[choice is classes[1] if ss is None else ss]
                assert c.prepared is prepared
                assert c.arraysize == (1 if selector in (tuple,dict) else 10000)
                assert c.decode_geometry and c.decode_vector
                if selector not in (tuple,dict):
                    assert all(token in type(c).__doc__ for token in ('10_000','fetchone','fetchmany','fetchall','schema','arraysize'))
                assert all(token in type(c).arraysize.__doc__ for token in ('10_000','PEP 249','result_memory_limit','total_result_memory_limit'))
                assert all(token in type(c).fetchmany.__doc__ for token in ('size=None','size=0','EOF','schema'))
                for f in (type(c).__iter__,type(c).__next__):
                    assert 'arraysize' in f.__doc__ and 'StopIteration' in f.__doc__, f.__doc__
                for key in ['decode_geometry','decode_vector']:
                    for obj in (conn,c):
                        for bad in [None,1,'True']:
                            try: setattr(obj,key,bad)
                            except TypeError: pass
                            else: raise AssertionError(key)
                c.close()
                assert c.decode_geometry and c.decode_vector
                for key in ['decode_geometry','decode_vector']:
                    try: setattr(c,key,False)
                    except m.InterfaceError: pass
                    else: raise AssertionError(key)
for bad in invalid:
    for fn in (conn.cursor,conn.transaction):
        try: fn(bad)
        except TypeError: pass
        else: raise AssertionError(bad)
conn.close()
for key in ['decode_geometry','decode_vector']:
    assert getattr(conn,key)
    try: setattr(conn,key,False)
    except m.InterfaceError: pass
    else: raise AssertionError(key)
"#,Some(&globals),None)
        })
    }
    #[test]
    fn preflight_preserves_deferred_close_and_old_result() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let (owner, mut peer) = connected_pair_with_limit(py, 1 << 20);
            let use_polars = crate::providers::skip_missing_pyarrow(py)?;
            let class = if use_polars {
                py.get_type::<PolarsCursor>()
            } else {
                py.get_type::<ArrowCursor>()
            };
            let c = owner.bind(py).call_method1("cursor", (class,))?;
            packets(&mut peer, &[(b'x', 3)]);
            c.call_method1("execute", ("SELECT 1",))?;
            c.call_method0("fetchone")?;
            let mut sent = [0; 13];
            peer.read_exact(&mut sent).unwrap();
            assert_eq!(&sent[4..], b"\x03SELECT 1");
            let conn = owner.borrow(py);
            let used = conn.native.result_pool.used();
            assert!(conn.native.defer_statement(99));
            let globals = PyDict::new(py);
            globals.set_item("conn", owner.bind(py))?;
            globals.set_item("c", &c)?;
            globals.set_item("package", if use_polars { "polars" } else { "pyarrow" })?;
            py.run(cr#"
import sys
extra = 'arrow' if package == 'pyarrow' else 'polars'
for reject_json in (True,False):
    c.decode_json = conn.decode_json = reject_json
    tx=conn.transaction(type(c))
    old=sys.modules[package]
    sys.modules[package]=None
    try:
        for action in [tx.__enter__,tx.__enter__,lambda: c.execute('select 2'),lambda: c.callproc('p')]:
            try: action()
            except Exception as e:
                if reject_json:
                    assert type(e).__name__=='NotSupportedError' and 'Use decode_json=False or a row cursor.' in str(e),repr(e)
                else:
                    assert isinstance(e,ModuleNotFoundError) and e.name==package and f'sqlaero[{extra}]' in str(e),repr(e)
            else: raise AssertionError()
    finally: sys.modules[package]=old
import types, numpy
conn.decode_vector=True
row=conn.cursor(dict,prepared=True)
no_buffer=types.ModuleType('numpy')
no_buffer.__version__='2.1.0'
for replacement in (None, types.ModuleType('numpy'), no_buffer):
    sys.modules['numpy']=replacement
    try:
        for action in (conn.transaction(dict).__enter__,lambda: row.execute('select 3'),lambda: row.callproc('proc')):
            try: action()
            except Exception as e:
                if replacement is None:
                    assert isinstance(e,ModuleNotFoundError) and e.name=='numpy' and 'sqlaero[vector]' in str(e),repr(e)
                else:
                    expected='numpy.frombuffer' if replacement is no_buffer else 'numpy >= 2.1.0'
                    assert type(e).__name__=='NotSupportedError' and e.code==65556 and expected in str(e),repr(e)
            else: raise AssertionError()
    finally: sys.modules['numpy']=numpy
"#,Some(&globals),None)?;
            assert_eq!(used, conn.native.result_pool.used());
            let lease = conn.native.try_command().unwrap();
            assert_eq!(conn.native.take_deferred_statement(&lease), Ok(Some(99)));
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0; 1]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert_eq!(c.call_method0("fetchall")?.len()?, 2);
            Ok(())
        })
    }
    #[test]
    fn columnar_buffered_and_ss_navigation() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            crate::_sqlaero(&PyModule::new(py, "navigation_native")?)?;
            let skip_arrow = crate::providers::skip_missing_pyarrow(py)?;
            for class in [
                py.get_type::<ArrowCursor>(),
                py.get_type::<PandasCursor>(),
                py.get_type::<PolarsCursor>(),
            ] {
                if skip_arrow && !class.is(py.get_type::<PolarsCursor>()) {
                    continue;
                }
                for ss in [false, true] {
                    let (owner, mut peer) = connected_pair_with_limit(py, 1 << 20);
                    let globals = PyDict::new(py);
                    globals.set_item("conn", owner.bind(py))?;
                    globals.set_item("cls", &class)?;
                    globals.set_item("ss", ss)?;
                    globals.set_item("skip_arrow", skip_arrow)?;
                    packets(&mut peer, &[(b'x', 7), (b'y', 0)]);
                    py.run(
                        cr#"
import pandas as pd
if not skip_arrow:
    import pyarrow as pa
c=conn.cursor(cls,streaming=ss)
try: c.fetchall()
except Exception as e: assert type(e).__name__=='InterfaceError', repr(e)
else: raise AssertionError()
c.execute('SELECT 1')
def check(t,n,name='x'):
    assert t.shape==(n,1),t
    assert list(t.column_names if not skip_arrow and isinstance(t,pa.Table) else t.columns)==[name],t
    if isinstance(t,pd.DataFrame):
        assert isinstance(t.index,pd.RangeIndex)
        assert (t.index.start,t.index.stop,t.index.step)==(0,n,1)
check(c.fetchmany(0),0)
check(c.fetchone(),1)
c.arraysize=2
check(c.fetchmany(None),2)
c.scroll(1)
check(next(c),2)
check(next(c),1)
try: next(c)
except StopIteration: pass
else: raise AssertionError()
assert c.fetchone() is None
check(c.fetchmany(5),0)
check(c.fetchall(),0)
if not ss:
    c.scroll(0,'absolute')
    check(c.fetchmany(3),3)
    check(c.fetchall(),4)
assert c.nextset() is True
assert c.fetchone() is None
check(c.fetchall(),0,'y')
check(c.fetchmany(0),0,'y')
assert c.nextset() is None
"#,
                        Some(&globals),
                        None,
                    )?;
                }
            }
            Ok(())
        })
    }
}
