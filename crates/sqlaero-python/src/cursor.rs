//! Thin public Cursor over one native incremental request and buffered Reader.

use crate::{
    config::{self, Argument},
    connection::{CommandRole, Connection},
    errors, metadata, output,
    py_util::SignedInteger,
    reader::{PrefixCredit, Reader},
    target::mysql::binding,
    types::OutputTypes,
};
use pyo3::exceptions::PyStopIteration;
use pyo3::prelude::*;
use pyo3::types::{PyInt, PyString};
use sqlaero_core::{
    charset::output::OutputCodec,
    error::ClientErrorCode,
    result::{
        chain::{Chain, Set as NativeSet},
        decode::Options,
        text::Response,
    },
    session::query::ConfirmedPrefix,
    session::{
        query::{CommandConfirmation, Query},
        shared::CommandLease,
    },
    transport::deadline::IoBudget,
};
use std::sync::{Mutex, MutexGuard};

#[derive(Default)]
struct Results {
    pending: Chain,
    batch: Option<u128>,
    failed: bool,
    started: bool,
    failure_note: Option<std::sync::Arc<errors::SavedFailure>>,
    stream: Option<crate::stream::Stream>,
    call_output: Option<std::sync::Arc<crate::call::Output>>,
}
type ReplacedResults = (
    Results,
    (
        Chain,
        Option<crate::stream::Stream>,
        Option<std::sync::Arc<errors::SavedFailure>>,
    ),
);
#[derive(Default)]
struct Collected {
    chain: Chain,
    prefix: ConfirmedPrefix,
    total: u128,
    total_unknown: bool,
    final_first_known: bool,
    statement_invalidated: bool,
}
impl Collected {
    /// Both ordinary requests and managed CALL count only their first public
    /// set. Private protocol/variable stages never enter this boundary.
    fn first_response(
        &mut self,
        py: Python<'_>,
        response: &Response,
        final_request: bool,
    ) -> PyResult<CommandConfirmation> {
        let confirmation = CommandConfirmation::from_response(response);
        self.first_confirmation(py, confirmation, final_request)?;
        Ok(confirmation)
    }

    fn first_confirmation(
        &mut self,
        py: Python<'_>,
        confirmation: CommandConfirmation,
        final_request: bool,
    ) -> PyResult<()> {
        self.total = self
            .total
            .checked_add(confirmation.count())
            .ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "batch first-result row count overflow",
                )
            })?;
        self.final_first_known |= final_request;
        Ok(())
    }
}

struct Publication {
    collected: Collected,
    live: Option<crate::stream::Stream>,
    result: PyResult<()>,
    call_output: Option<std::sync::Arc<crate::call::Output>>,
}

/// Restore the native stream at every ordinary exit. Unwinding retires its
/// Cursor and lets the unfinished native token disable the wire without I/O.
struct HeldStream<'a> {
    cursor: &'a CursorCore,
    value: Option<crate::stream::Stream>,
}

/// Keep the one current prepared handle outside state locks during Python
/// checkpoints and wire work. A mandatory concurrent retirement prevents it
/// from being restored and lets its native Drop record safe release instead.
struct HeldStatement<'a> {
    cursor: &'a CursorCore,
    value: Option<crate::statement::Cached>,
}
impl Drop for HeldStatement<'_> {
    fn drop(&mut self) {
        let Some(value) = self.value.take() else {
            return;
        };
        let old = {
            let mut slot = self
                .cursor
                .statement
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.cursor.reader.is_closed() {
                Some(value)
            } else {
                slot.replace(value)
            }
        };
        drop(old);
    }
}
impl HeldStream<'_> {
    fn get(&mut self, py: Python<'_>) -> PyResult<&mut crate::stream::Stream> {
        self.value.as_mut().ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "stream owner was already released",
            )
        })
    }
}
impl Drop for HeldStream<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.cursor.reader.retire();
        }
        let Some(mut value) = self.value.take() else {
            return;
        };
        value.returned();
        let old = {
            let mut state = self
                .cursor
                .results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.cursor.reader.is_closed() {
                Some(value)
            } else {
                state.stream.replace(value)
            }
        };
        drop(old);
    }
}

struct Settings {
    options: Options,
    arraysize: SignedInteger,
}
#[derive(Clone, Copy)]
struct Counts {
    rows: u128,
    last_id: Option<u64>,
    warnings: u128,
}
/// Independent buffered result and read position. Commands use their owning
/// Connection; local fetches never acquire the connection's network lease.
pub(crate) struct CursorCore {
    pub(crate) connection: Py<Connection>,
    reader: Reader,
    settings: Mutex<Settings>,
    counts: Mutex<Option<Counts>>,
    results: Mutex<Results>,
    streaming: bool,
    prepared: bool,
    statement: Mutex<Option<crate::statement::Cached>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CursorFormat {
    Tuple,
    Dict,
    Arrow,
    Pandas,
    Polars,
}
pub(crate) struct ExecutionOutput {
    pub(crate) types: Py<OutputTypes>,
    pub(crate) class: Option<Py<pyo3::types::PyType>>,
}
impl CursorFormat {
    pub(crate) fn provider(self) -> Option<crate::providers::ColumnarProvider> {
        use crate::providers::ColumnarProvider;
        match self {
            Self::Tuple | Self::Dict => None,
            Self::Arrow => Some(ColumnarProvider::Arrow),
            Self::Pandas => Some(ColumnarProvider::Pandas),
            Self::Polars => Some(ColumnarProvider::Polars),
        }
    }
    pub(crate) fn arraysize(self) -> usize {
        if self.provider().is_some() { 10_000 } else { 1 }
    }
    pub(crate) fn preflight(
        self,
        py: Python<'_>,
        options: Options,
        base: &Py<OutputTypes>,
    ) -> PyResult<Option<ExecutionOutput>> {
        use crate::{providers, types::ColumnarApi};
        if self.provider().is_some() && options.decode_json {
            return Err(errors::client(
                py,
                ClientErrorCode::OutputUnsupported,
                "Columnar cursors cannot decode JSON into Python objects. Use decode_json=False or a row cursor.",
            ));
        }
        let (vector, columnar) = match self {
            Self::Tuple | Self::Dict if !options.decode_vector => return Ok(None),
            Self::Tuple | Self::Dict => (
                Some(capability(py, providers::load_numpy_vector(py))?),
                None,
            ),
            Self::Arrow => (
                None,
                Some(ColumnarApi::Arrow(capability(
                    py,
                    providers::load_pyarrow_output(py),
                )?)),
            ),
            Self::Pandas => (
                None,
                Some(ColumnarApi::Pandas(capability(
                    py,
                    providers::load_pandas_output(py),
                )?)),
            ),
            Self::Polars => (
                None,
                Some(ColumnarApi::Polars(capability(
                    py,
                    providers::load_polars_output(py),
                )?)),
            ),
        };
        // Freeze the result class alongside the consumer. A later replacement
        // in sys.modules must not change validation of an existing result.
        let class = match &columnar {
            None => None,
            Some(ColumnarApi::Polars(api)) => Some(api.data_frame.clone_ref(py)),
            Some(api) => {
                let (package, export) = match api {
                    ColumnarApi::Arrow(_) => (b"pyarrow".as_slice(), b"Table".as_slice()),
                    _ => (b"pandas".as_slice(), b"DataFrame".as_slice()),
                };
                let missing = || {
                    errors::client(
                        py,
                        ClientErrorCode::OutputUnsupported,
                        "The selected output provider lacks its public result class",
                    )
                };
                let module = providers::loaded_module(
                    &providers::module_dict(py),
                    &PyString::from_bytes(py, package)?,
                )?
                .ok_or_else(missing)?;
                Some(
                    module
                        .dict()
                        .get_item(PyString::from_bytes(py, export)?)?
                        .ok_or_else(missing)?
                        .cast_into::<pyo3::types::PyType>()
                        .map_err(|_| missing())?
                        .unbind(),
                )
            }
        };
        Ok(Some(ExecutionOutput {
            types: Py::new(py, base.get().with_outputs(py, vector, columnar))?,
            class,
        }))
    }
}
fn capability<T>(py: Python<'_>, result: PyResult<T>) -> PyResult<T> {
    let Err(error) = result else { return result };
    if error
        .value(py)
        .is_exact_instance_of::<pyo3::exceptions::PyNotImplementedError>()
    {
        let args = errors::attribute(error.value(py), c"args")?;
        if let Ok(args) = args.cast_exact::<pyo3::types::PyTuple>()
            && args.len() == 2
            && let Ok(package) = args.get_item(0)?.cast_into_exact::<PyString>()
            && let Ok(requirement) = args.get_item(1)?.cast_into_exact::<PyString>()
            && let Ok(package) = package.to_str()
            && let Ok(requirement) = requirement.to_str()
        {
            let message = match (package, requirement) {
                ("numpy", "dtype" | "frombuffer")
                | ("pyarrow", "RecordBatchReader" | "RecordBatchReader.from_stream")
                | ("pandas", "ArrowDtype")
                | ("polars", "DataFrame") => {
                    format_args!("Output requires callable {package}.{requirement}")
                }
                ("pyarrow", ">=15.0.0" | ">=16.0.0")
                | ("pandas", ">=2.2.2")
                | ("polars", ">=1.10.0")
                | ("numpy", ">=1.26.0") => {
                    format_args!("Output requires {package} >= {}", &requirement[2..])
                }
                _ => return Err(error),
            };
            return Err(errors::client_format(
                py,
                ClientErrorCode::OutputUnsupported,
                message,
            ));
        }
    }
    Err(error)
}
/// Independent buffered tuple rows; default Connection.cursor() result.
///
/// Complete owned results remain locally fetchable after Connection close;
/// this Cursor's own close forbids further fetch. Current-set rows remain
/// available for backward scroll after EOF until abandoned or replaced.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Cursor {
    core: CursorCore,
}
/// Buffered dictionary rows over the same native result implementation.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct DictCursor {
    core: CursorCore,
}
/// Tuple rows received incrementally from the original native response.
/// Prepared callproc with explicit OUT/INOUT may look ahead at most two native
/// rows to identify the actual output flag; ordinary queries return at headers.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct SSCursor {
    core: CursorCore,
}
/// Dictionary rows received incrementally through the same native response.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct SSDictCursor {
    core: CursorCore,
}
/// Buffered pyarrow.Table results. Default arraysize = 10_000.
/// fetchone() returns one row in this format or None at EOF.
/// fetchmany() and fetchall() preserve the full schema for zero rows.
/// Iteration yields batches of up to arraysize rows.
/// Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
/// are always strict, even when row fallback options are enabled.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct ArrowCursor {
    core: CursorCore,
}
/// Streaming pyarrow.Table results. Default arraysize = 10_000.
/// fetchone() returns one row in this format or None at EOF.
/// fetchmany() and fetchall() preserve the full schema for zero rows.
/// Iteration yields batches of up to arraysize rows.
/// Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
/// are always strict, even when row fallback options are enabled.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct SSArrowCursor {
    core: CursorCore,
}

#[cfg(test)]
impl SSArrowCursor {
    pub(crate) fn expire_stream_budget(&self, py: Python<'_>) -> PyResult<()> {
        let mut held = self.core.hold_stream(py)?.unwrap();
        held.get(py)?.budget = IoBudget::new(
            sqlaero_core::transport::deadline::TimeoutKind::Operation,
            Some(std::time::Duration::ZERO),
            None,
            None,
        );
        Ok(())
    }
}
/// Buffered pandas.DataFrame results. Default arraysize = 10_000.
/// Requires pyarrow at runtime and uses only Arrow-backed dtypes.
/// fetchone() returns one row in this format or None at EOF.
/// fetchmany() and fetchall() preserve the full schema for zero rows.
/// Iteration yields batches of up to arraysize rows.
/// Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
/// are always strict, even when row fallback options are enabled.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct PandasCursor {
    core: CursorCore,
}
/// Streaming pandas.DataFrame results. Default arraysize = 10_000.
/// Requires pyarrow at runtime and uses only Arrow-backed dtypes.
/// fetchone() returns one row in this format or None at EOF.
/// fetchmany() and fetchall() preserve the full schema for zero rows.
/// Iteration yields batches of up to arraysize rows.
/// Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
/// are always strict, even when row fallback options are enabled.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct SSPandasCursor {
    core: CursorCore,
}
/// Buffered polars.DataFrame results. Default arraysize = 10_000.
/// fetchone() returns one row in this format or None at EOF.
/// fetchmany() and fetchall() preserve the full schema for zero rows.
/// Iteration yields batches of up to arraysize rows.
/// Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
/// are always strict, even when row fallback options are enabled.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct PolarsCursor {
    core: CursorCore,
}
/// Streaming polars.DataFrame results. Default arraysize = 10_000.
/// fetchone() returns one row in this format or None at EOF.
/// fetchmany() and fetchall() preserve the full schema for zero rows.
/// Iteration yields batches of up to arraysize rows.
/// Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
/// are always strict, even when row fallback options are enabled.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct SSPolarsCursor {
    core: CursorCore,
}
impl std::ops::Deref for SSCursor {
    type Target = CursorCore;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}
impl std::ops::Deref for SSDictCursor {
    type Target = CursorCore;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}
impl std::ops::Deref for Cursor {
    type Target = CursorCore;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}
impl std::ops::Deref for DictCursor {
    type Target = CursorCore;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

enum CloseBudget<'a> {
    Standalone,
    Transaction(Option<&'a mut IoBudget>),
}

/// Typed owners let transaction cleanup use Rust dispatch rather than Python
/// method lookup, arbitrary subclasses or a second result implementation.
pub(crate) enum CursorHandle {
    ArrowCursor(Py<ArrowCursor>),
    SSArrowCursor(Py<SSArrowCursor>),
    PandasCursor(Py<PandasCursor>),
    SSPandasCursor(Py<SSPandasCursor>),
    PolarsCursor(Py<PolarsCursor>),
    SSPolarsCursor(Py<SSPolarsCursor>),
    Tuple(Py<Cursor>),
    Dictionary(Py<DictCursor>),
    StreamingTuple(Py<SSCursor>),
    StreamingDictionary(Py<SSDictCursor>),
}
impl CursorHandle {
    pub(crate) fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::ArrowCursor(value) => Self::ArrowCursor(value.clone_ref(py)),
            Self::SSArrowCursor(value) => Self::SSArrowCursor(value.clone_ref(py)),
            Self::PandasCursor(value) => Self::PandasCursor(value.clone_ref(py)),
            Self::SSPandasCursor(value) => Self::SSPandasCursor(value.clone_ref(py)),
            Self::PolarsCursor(value) => Self::PolarsCursor(value.clone_ref(py)),
            Self::SSPolarsCursor(value) => Self::SSPolarsCursor(value.clone_ref(py)),
            Self::Tuple(value) => Self::Tuple(value.clone_ref(py)),
            Self::Dictionary(value) => Self::Dictionary(value.clone_ref(py)),
            Self::StreamingTuple(value) => Self::StreamingTuple(value.clone_ref(py)),
            Self::StreamingDictionary(value) => Self::StreamingDictionary(value.clone_ref(py)),
        }
    }
    pub(crate) fn with_core<T>(&self, action: impl FnOnce(&CursorCore, &Py<PyAny>) -> T) -> T {
        match self {
            Self::ArrowCursor(value) => action(&value.get().core, value.as_any()),
            Self::SSArrowCursor(value) => action(&value.get().core, value.as_any()),
            Self::PandasCursor(value) => action(&value.get().core, value.as_any()),
            Self::SSPandasCursor(value) => action(&value.get().core, value.as_any()),
            Self::PolarsCursor(value) => action(&value.get().core, value.as_any()),
            Self::SSPolarsCursor(value) => action(&value.get().core, value.as_any()),
            Self::Tuple(value) => action(&value.get().core, value.as_any()),
            Self::Dictionary(value) => action(&value.get().core, value.as_any()),
            Self::StreamingTuple(value) => action(&value.get().core, value.as_any()),
            Self::StreamingDictionary(value) => action(&value.get().core, value.as_any()),
        }
    }
    pub(crate) fn object(&self, py: Python<'_>) -> Py<PyAny> {
        self.with_core(|_, object| object.clone_ref(py))
    }
    pub(crate) fn close_for_transaction(
        &self,
        py: Python<'_>,
        shared: Option<&mut IoBudget>,
    ) -> PyResult<()> {
        self.with_core(|core, _| core.close_with_budget(py, CloseBudget::Transaction(shared)))
    }
    pub(crate) fn retire(&self, _py: Python<'_>) {
        self.with_core(|core, _| core.retire())
    }
    pub(crate) fn finish_response(&self, py: Python<'_>, budget: &IoBudget) -> PyResult<()> {
        self.with_core(|core, _| core.finish_response(py, budget))
    }
}
impl CursorCore {
    fn hold_stream(&self, py: Python<'_>) -> PyResult<Option<HeldStream<'_>>> {
        let value = self.results(py)?.stream.take();
        let Some(value) = value else {
            return Ok(None);
        };
        let mut held = HeldStream {
            cursor: self,
            value: Some(value),
        };
        held.get(py)?.enter(py)?;
        Ok(Some(held))
    }

    fn hold_statement(&self, py: Python<'_>) -> PyResult<HeldStatement<'_>> {
        let value = self
            .statement
            .lock()
            .map_err(|_| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "The Cursor's prepared handle slot is unavailable",
                )
            })?
            .take();
        Ok(HeldStatement {
            cursor: self,
            value,
        })
    }

    fn stream_event(
        &self,
        py: Python<'_>,
        stream: &mut crate::stream::Stream,
        event: crate::stream::Event,
    ) -> PyResult<()> {
        use sqlaero_core::result::text::StreamEvent;
        match event.value {
            StreamEvent::Header(header) => {
                let codec=event.codec.ok_or_else(||errors::client(py,ClientErrorCode::UnsupportedCharset,"The current streaming result's metadata encoding is unknown or unsupported; no older encoding was substituted"))?;
                stream.rows = Some(
                    self.reader
                        .stream_header(py, header, stream.options, codec)?,
                );
                *self.counters(py)? = None;
            }
            StreamEvent::Rows(batch) => {
                let rows = stream.rows.as_mut().ok_or_else(|| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "stream rows have no current header",
                    )
                })?;
                rows.push(batch)
                    .map_err(|error| output::memory(py, error))?;
            }
            StreamEvent::End {
                tail,
                completion,
                total_rows,
                ..
            } => {
                let count = total_rows.map_or_else(
                    || u128::from(completion.affected_rows()),
                    |count| count as u128,
                );
                *self.counters(py)? = Some(Counts {
                    rows: count,
                    last_id: completion.last_insert_id(),
                    warnings: u128::from(completion.warnings()),
                });
                self.results(py)?.batch = stream.batch;
                if let Some((before, after)) = event.charset_change {
                    let connection = self.connection.borrow(py);
                    return Err(stream.charset_failure(py, &connection, before, after));
                }
                if let Some(rows) = &mut stream.rows {
                    if let Some(tail) = tail {
                        rows.push(tail).map_err(|error| output::memory(py, error))?;
                    }
                    self.reader.finish_stream(
                        py,
                        rows,
                        total_rows.ok_or_else(|| {
                            errors::client(
                                py,
                                ClientErrorCode::InternalState,
                                "row stream ended as a command result",
                            )
                        })?,
                    )?;
                } else {
                    self.reader.clear_result(py)?;
                }
            }
        }
        Ok(())
    }

    fn save_stream_failure(
        &self,
        py: Python<'_>,
        error: &PyErr,
        stream: &crate::stream::Stream,
    ) -> PyResult<()> {
        if stream.statement_invalidated {
            let old = self
                .statement
                .lock()
                .map_err(|_| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "The prepared handle slot is unavailable",
                    )
                })?
                .take();
            drop(old);
        }
        let snapshot = errors::SavedFailure::capture(py, error)
            .ok()
            .map(std::sync::Arc::new);
        let previous = {
            let mut state = self.results(py)?;
            if self.reader.is_closed() {
                return Ok(());
            }
            state.failed = true;
            // All stream consumers share this failure boundary, including
            // nextset's discard path, not only fetch's row-publication path.
            state.batch = stream.batch;
            std::mem::replace(&mut state.failure_note, snapshot)
        };
        drop(previous);
        Ok(())
    }

    /// A failed local set publication is a terminal navigation boundary, not
    /// permission to skip to a later set. Keep the immediate error unchanged;
    /// snapshots may fail independently and cannot retain arbitrary traceback.
    fn save_set_failure(&self, py: Python<'_>, error: &PyErr) -> PyResult<()> {
        let snapshot = errors::SavedFailure::capture(py, error)
            .ok()
            .map(std::sync::Arc::new);
        let previous = {
            let mut state = self.results(py)?;
            if self.reader.is_closed() {
                return Ok(());
            }
            state.failed = true;
            (
                std::mem::take(&mut state.pending),
                std::mem::replace(&mut state.failure_note, snapshot),
            )
        };
        // A diagnostic can own Python references. Release them after the lock.
        drop(previous);
        Ok(())
    }

    fn drain_current(
        &self,
        py: Python<'_>,
        connection: &Connection,
        stream: &mut crate::stream::Stream,
    ) -> PyResult<()> {
        if stream.failed {
            return Ok(());
        }
        let Some(rows) = &mut stream.rows else {
            return Ok(());
        };
        rows.discard();
        self.reader.sync_stream_position(py, rows)?;
        if rows.is_complete() {
            return Ok(());
        }
        if stream.pending.as_ref().is_some_and(|event| {
            matches!(
                event.value,
                sqlaero_core::result::text::StreamEvent::Rows(_)
            )
        }) {
            stream.pending = None;
        }
        stream.discard_current(py)?;
        let event = stream.advance(py, connection, usize::MAX)?;
        match event.value {
            sqlaero_core::result::text::StreamEvent::End {
                tail,
                completion,
                total_rows,
                metadata_status,
            } => {
                drop(tail);
                if let Some(total) = total_rows
                    && let Some(rows) = &mut stream.rows
                {
                    let remaining = total.checked_sub(rows.position()).ok_or_else(|| {
                        errors::internal_state(py, "Drained row count precedes the stream position")
                    })?;
                    rows.advance_unbuffered(py, remaining)?;
                }
                self.stream_event(
                    py,
                    stream,
                    crate::stream::Event {
                        value: sqlaero_core::result::text::StreamEvent::End {
                            tail: None,
                            completion,
                            total_rows,
                            metadata_status,
                        },
                        codec: None,
                        charset_change: event.charset_change,
                    },
                )?;
                Ok(())
            }
            _ => Err(errors::client(
                py,
                ClientErrorCode::InternalState,
                "discarding the current row result produced a nonterminal delivery",
            )),
        }
    }

    fn next_stream(&self, py: Python<'_>) -> PyResult<Option<bool>> {
        let Some(mut held) = self.hold_stream(py)? else {
            self.reader.end_set(py)?;
            return Ok(None);
        };
        let stream = held.get(py)?;
        let connection = self.connection.borrow(py);
        let result = (|| {
            if connection.native.is_closed() && !stream.finished() {
                return Err(errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "Cannot switch to an unfinished streaming result because its Connection is closed; complete local results remain independently readable",
                ));
            }
            self.reader.end_set(py)?;
            self.drain_current(py, &connection, stream)?;
            stream.rows = None;
            if stream.pending.is_none() && stream.finished() {
                return Ok(None);
            }
            let Some(event) = stream.advance_optional(py, &connection, 1)? else {
                return Ok(None);
            };
            if matches!(
                event.value,
                sqlaero_core::result::text::StreamEvent::Rows(_)
            ) {
                return Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "next result has rows without a column header",
                ));
            }
            if let Err(error) = self.stream_event(py, stream, event) {
                if stream.owns_wire() {
                    stream.abort(&connection);
                }
                return Err(error);
            }
            Ok(Some(true))
        })();
        if let Err(error) = &result {
            self.save_stream_failure(py, error, stream)?;
        }
        result
    }

    fn drain_response(
        &self,
        py: Python<'_>,
        connection: &Connection,
        stream: &mut crate::stream::Stream,
    ) -> PyResult<()> {
        self.drain_current(py, connection, stream)?;
        stream.rows = None;
        while stream.pending.is_some() || !stream.finished() {
            let Some(event) = stream.advance_optional(py, connection, usize::MAX)? else {
                break;
            };
            if matches!(
                event.value,
                sqlaero_core::result::text::StreamEvent::Header(_)
            ) {
                stream.discard_current(py)?;
            }
            // Later sets never replace the selected metadata or counters.
        }
        Ok(())
    }

    fn close_cursor(&self, py: Python<'_>, close_budget: CloseBudget<'_>) -> PyResult<()> {
        let _operation = self.reader.operation(py)?;
        let mut stream = self.results(py)?.stream.take();
        let connection = self.connection.borrow(py);
        // Draining can finish the stream. Select the close budget before it does.
        let draining = stream
            .as_ref()
            .is_some_and(crate::stream::Stream::owns_wire);
        let result = (|| {
            if let Some(stream) = stream.as_mut().filter(|_| draining) {
                stream.enter(py)?;
                if !connection.native.is_closed() {
                    match &close_budget {
                        CloseBudget::Standalone => {}
                        CloseBudget::Transaction(None) => {
                            stream.abort(&connection);
                            return Ok(());
                        }
                        CloseBudget::Transaction(Some(enclosing)) => {
                            if let Err(error) = stream.budget.cap_total(enclosing) {
                                stream.abort(&connection);
                                return Err(errors::timeout(py, error));
                            }
                        }
                    }
                    self.drain_response(py, &connection, stream)?;
                }
            }
            Ok(())
        })();
        if let Some(stream) = &stream {
            self.results(py)?.batch = stream.batch;
        }
        let handle = self
            .statement
            .lock()
            .map_err(|_| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "The prepared handle slot is unavailable",
                )
            })?
            .take();
        let had_handle = handle.is_some();
        drop(handle);
        let release: PyResult<()> = (|| {
            if !had_handle || connection.native.is_closed() {
                return Ok(());
            }
            let mut lease = match connection.native.try_command() {
                Ok(lease) => lease,
                Err(sqlaero_core::session::shared::AccessError::Busy) => return Ok(()),
                Err(sqlaero_core::session::shared::AccessError::Closed) => return Ok(()),
                Err(error) => return Err(errors::access(py, error)),
            };
            let mut local;
            let budget = match close_budget {
                CloseBudget::Standalone => {
                    local = connection.runtime(py)?.timeouts.operation();
                    stream
                        .as_mut()
                        .filter(|_| draining)
                        .map_or(&mut local, |stream| &mut stream.budget)
                }
                // Flush takes ownership of the queued ID before its first checkpoint.
                // Leave it queued for the next command if exit has no time left.
                CloseBudget::Transaction(None) => return Ok(()),
                CloseBudget::Transaction(Some(shared)) => {
                    if shared.check().is_err() {
                        return Ok(());
                    }
                    shared
                }
            };
            crate::statement::flush(py, &connection, &mut lease, budget).map_err(PyErr::from)
        })();
        let result = match (result, release) {
            (Err(primary), Err(cleanup)) => {
                errors::additional(py, &primary, cleanup, "cursor.statement_close");
                Err(primary)
            }
            (Ok(()), result) | (result, Ok(())) => result,
        };
        self.reader.retire();
        let old = {
            let mut state = self.results(py)?;
            (
                state.failure_note.take(),
                std::mem::take(&mut state.pending),
            )
        };
        drop(old);
        drop(stream);
        result
    }

    pub(crate) fn finish_response(&self, py: Python<'_>, enclosing: &IoBudget) -> PyResult<()> {
        // Buffered/local reads do not acquire a network-cleanup operation and
        // therefore cannot block a legal transaction command on their own.
        let needs_wire = self
            .results(py)?
            .stream
            .as_ref()
            .is_some_and(crate::stream::Stream::owns_wire);
        if !needs_wire {
            return Ok(());
        }
        let _operation = self.reader.operation(py)?;
        let Some(mut held) = self.hold_stream(py)? else {
            return Ok(());
        };
        let stream = held.get(py)?;
        let connection = self.connection.borrow(py);
        if connection.native.is_closed() || !stream.owns_wire() {
            return Ok(());
        }
        if let Err(error) = stream.budget.cap_total(enclosing) {
            stream.abort(&connection);
            return Err(errors::timeout(py, error));
        }
        let result = self.drain_response(py, &connection, stream);
        self.results(py)?.batch = stream.batch;
        if let Err(error) = &result {
            self.save_stream_failure(py, error, stream)?;
        }
        result
    }

    fn check_stream_failure(&self, py: Python<'_>) -> PyResult<()> {
        let (failed, snapshot) = {
            let state = self.results(py)?;
            (
                state.failed,
                state.failure_note.as_ref().map(std::sync::Arc::clone),
            )
        };
        if let Some(snapshot) = snapshot {
            return Err(snapshot.restore(py));
        }
        if failed {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "The original stream failure could not be saved for reconstruction; this is a retained diagnostic limitation, not a new database failure",
            ));
        }
        Ok(())
    }

    fn stream_scroll(&self, py: Python<'_>, value: &Bound<'_, PyAny>, mode: &str) -> PyResult<()> {
        let _operation = self.reader.operation(py)?;
        self.reader.open(py)?;
        let absolute = Reader::scroll_absolute(py, value, mode)?;
        // Resume the operation before invoking the index protocol: time spent
        // inside this API is library work, not the caller's between-call idle.
        // HeldStream restores ownership without keeping a state lock across it.
        let mut held = self.hold_stream(py)?;
        let offset = self.reader.scroll_offset(
            py,
            value,
            "scroll target exceeds the representable native row range; the position is unchanged",
        )?;
        let current = self.reader.position(py)?;
        let target = if absolute {
            Some(offset)
        } else {
            (current as i128).checked_add(offset)
        };
        let target = target
            .filter(|target| *target >= 0)
            .and_then(|target| usize::try_from(target).ok())
            .ok_or_else(|| {
                errors::builtin_message::<pyo3::exceptions::PyIndexError>(
                    py,
                    "scroll target is outside the native row range; the position is unchanged",
                )
            })?;
        if target < current {
            return Err(errors::client(
                py,
                ClientErrorCode::UnsupportedCapability,
                "Streaming cursors support forward navigation only; no rows were replayed",
            ));
        }
        let Some(held) = &mut held else {
            return self.reader.forward_to(py, target);
        };
        let stream = held.get(py)?;
        if stream.rows.is_none() {
            return self.reader.forward_to(py, target);
        }
        let connection = self.connection.borrow(py);
        let incomplete = stream.rows.as_ref().is_some_and(|rows| !rows.is_complete());
        if incomplete && target != current {
            self.check_stream_failure(py)?;
        }
        if incomplete
            && stream.owns_wire()
            && let Err(error) = crate::control::check(py, &stream.budget)
        {
            stream.abort(&connection);
            self.save_stream_failure(py, &error, stream)?;
            return Err(error);
        }
        self.reader.open(py)?;
        if target == current {
            return Ok(());
        }
        let rows = stream.rows.as_mut().ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "stream row owner is unavailable",
            )
        })?;
        if !rows.is_complete() && connection.native.is_closed() {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Cannot scroll an unfinished streaming result after its Connection closed",
            ));
        }
        let requested = target - current;
        let remaining = requested - self.reader.skip_stream_cached(py, rows, requested)?;
        if remaining == 0 {
            return Ok(());
        }
        if !rows.is_complete() {
            let result = stream
                .skip(py, &connection, &self.reader, remaining)
                .and_then(|event| {
                    self.reader.open(py)?;
                    if let Some(event) = event {
                        if matches!(
                            event.value,
                            sqlaero_core::result::text::StreamEvent::Rows(_)
                        ) {
                            stream.pending = Some(event);
                        } else {
                            self.stream_event(py, stream, event)?;
                            if let Some(rows) = &mut stream.rows {
                                self.reader.skip_stream_cached(
                                    py,
                                    rows,
                                    target - rows.position(),
                                )?;
                            }
                        }
                    }
                    Ok(())
                });
            if let Err(error) = result {
                if !stream.resource_paused
                    && let Err(recording) = self.save_stream_failure(py, &error, stream)
                {
                    errors::additional(py, &error, recording, "cursor.scroll.failure_boundary");
                }
                return Err(error);
            }
        }
        let actual = self.reader.position(py)?;
        if actual == target {
            Ok(())
        } else {
            Err(errors::builtin_format::<pyo3::exceptions::PyIndexError>(
                py,
                format_args!(
                    "scroll target {target} is beyond EOF; the streaming cursor actually skipped to position {actual}",
                ),
            ))
        }
    }

    fn receive_stream_event(
        &self,
        py: Python<'_>,
        connection: &Connection,
        stream: &mut crate::stream::Stream,
        remaining: usize,
    ) -> PyResult<()> {
        let result = stream
            .reserve(py, connection)
            .and_then(|()| stream.advance(py, connection, remaining))
            .and_then(|event| self.stream_event(py, stream, event));
        if let Err(error) = &result
            && !stream.resource_paused
        {
            self.save_stream_failure(py, error, stream)?;
        }
        result
    }

    fn abort_expired_fetch(
        &self,
        py: Python<'_>,
        connection: &Connection,
        stream: &mut crate::stream::Stream,
        error: &PyErr,
    ) {
        if stream.owns_wire() && stream.budget.check().is_err() {
            stream.abort(connection);
            if let Err(recording) = self.save_stream_failure(py, error, stream) {
                errors::additional(py, error, recording, "cursor.fetch.failure_boundary");
            }
        }
    }

    fn stream_fetch<'py>(
        &self,
        py: Python<'py>,
        count: Option<usize>,
        one: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _operation = self.reader.operation(py)?;
        self.reader.open(py)?;
        let Some(mut held) = self.hold_stream(py)? else {
            return self.reader.read_owned(py, count, one);
        };
        let stream = held.get(py)?;
        if stream.rows.is_none() {
            let output = self.reader.read_owned(py, count, one)?;
            self.reader.release_consumed();
            return Ok(output);
        }
        if stream.rows.as_ref().is_some_and(|rows| !rows.is_complete()) {
            self.check_stream_failure(py)?;
        }
        let connection = self.connection.borrow(py);
        let columnar = self.reader.format.provider().is_some();
        loop {
            let rows = stream.rows.as_mut().ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "stream row owner is unavailable",
                )
            })?;
            if !rows.is_complete() && connection.native.is_closed() {
                return Err(errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "Cannot fetch an unfinished streaming result because its Connection is closed; cached partial rows are not a complete local result",
                ));
            }
            let enough = count.is_some_and(|n| rows.available() >= n);
            if rows.is_complete()
                || (enough && (!columnar || count == Some(0) || rows.available() != 1))
            {
                break;
            }
            let remaining = count.map_or(usize::MAX, |n| n.saturating_sub(rows.available()));
            let available = rows.available();
            let mut limit = remaining;
            let mut prefix = None;
            if columnar && available == 0 {
                limit = 1;
            } else if columnar {
                match self.reader.prefix_credit(
                    py,
                    rows,
                    &stream.budget,
                    remaining,
                    connection.compressed(),
                ) {
                    Ok(PrefixCredit::Batch(guard, rows)) => {
                        prefix = Some(guard);
                        limit = rows;
                    }
                    Ok(PrefixCredit::Single(guard)) => {
                        prefix = Some(guard);
                        limit = 1;
                    }
                    Ok(PrefixCredit::Impossible(failure)) => {
                        let error = output::memory(py, failure);
                        stream.abort(&connection);
                        errors::note(
                            py,
                            &error,
                            "The current row and minimum columnar output cannot fit the result memory limit. The unfinished Connection was retired.",
                        );
                        self.save_stream_failure(py, &error, stream)?;
                        return Err(error);
                    }
                    Ok(PrefixCredit::Pause(failure)) => {
                        let error = output::memory(py, failure);
                        errors::note(
                            py,
                            &error,
                            "The streaming prefix was retained. Release other result owners or retry with a smaller fetch.",
                        );
                        return Err(error);
                    }
                    Err(error) => {
                        self.abort_expired_fetch(py, &connection, stream, &error);
                        return Err(error);
                    }
                }
            }
            if enough {
                break;
            }
            self.receive_stream_event(py, &connection, stream, limit)?;
            drop(prefix);
        }
        let rows = stream.rows.as_mut().ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "stream rows were released before output",
            )
        })?;
        let incomplete = !rows.is_complete();
        let local = IoBudget::new(
            sqlaero_core::transport::deadline::TimeoutKind::Operation,
            None,
            None,
            None,
        );
        let budget = if incomplete { &stream.budget } else { &local };
        let result=self.reader.stream_read(py,rows,count,one,budget,|| {
            if incomplete && connection.native.is_closed() {Err(errors::client(py,ClientErrorCode::SessionState,"The Connection closed during conversion of an unfinished streaming result; the fetch position was not advanced"))} else {Ok(())}
        });
        if incomplete && let Err(error) = &result {
            self.abort_expired_fetch(py, &connection, stream, error);
        }
        result
    }
    /// Stop future operations after mandatory transaction cleanup failed. Any
    /// already active Reader operation retains and releases its own data.
    pub(crate) fn retire(&self) {
        self.reader.retire();
        let statement = self
            .statement
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(statement);
        let old = {
            let mut state = match self.results.lock() {
                Ok(state) => state,
                Err(error) => error.into_inner(),
            };
            (
                state.failure_note.take(),
                std::mem::take(&mut state.pending),
                state.stream.take(),
            )
        };
        // An idle unread stream retires its wire owner here. If another Reader
        // operation owns it, HeldStream observes retirement on return instead.
        // Python diagnostic objects and native buffers are dropped unlocked.
        drop(old);
    }

    fn with_format(
        connection: Py<Connection>,
        types: Py<OutputTypes>,
        options: Options,
        format: CursorFormat,
        streaming: bool,
        prepared: bool,
    ) -> Self {
        Self {
            connection,
            reader: Reader::with_format(types, format),
            settings: Mutex::new(Settings {
                options,
                arraysize: SignedInteger::Small(format.arraysize() as i128),
            }),
            counts: Mutex::new(None),
            results: Mutex::new(Results::default()),
            streaming,
            prepared,
            statement: Mutex::new(None),
        }
    }
    pub(crate) fn create(
        py: Python<'_>,
        connection: Py<Connection>,
        types: Py<OutputTypes>,
        options: Options,
        format: CursorFormat,
        streaming: bool,
        prepared: bool,
    ) -> PyResult<CursorHandle> {
        let core = Self::with_format(connection, types, options, format, streaming, prepared);
        match (streaming, format) {
            (false, CursorFormat::Arrow) => {
                Py::new(py, ArrowCursor { core }).map(CursorHandle::ArrowCursor)
            }
            (true, CursorFormat::Arrow) => {
                Py::new(py, SSArrowCursor { core }).map(CursorHandle::SSArrowCursor)
            }
            (false, CursorFormat::Pandas) => {
                Py::new(py, PandasCursor { core }).map(CursorHandle::PandasCursor)
            }
            (true, CursorFormat::Pandas) => {
                Py::new(py, SSPandasCursor { core }).map(CursorHandle::SSPandasCursor)
            }
            (false, CursorFormat::Polars) => {
                Py::new(py, PolarsCursor { core }).map(CursorHandle::PolarsCursor)
            }
            (true, CursorFormat::Polars) => {
                Py::new(py, SSPolarsCursor { core }).map(CursorHandle::SSPolarsCursor)
            }

            (false, CursorFormat::Tuple) => Py::new(py, Cursor { core }).map(CursorHandle::Tuple),
            (false, CursorFormat::Dict) => {
                Py::new(py, DictCursor { core }).map(CursorHandle::Dictionary)
            }
            (true, CursorFormat::Tuple) => {
                Py::new(py, SSCursor { core }).map(CursorHandle::StreamingTuple)
            }
            (true, CursorFormat::Dict) => {
                Py::new(py, SSDictCursor { core }).map(CursorHandle::StreamingDictionary)
            }
        }
    }
    fn settings(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, Settings>> {
        self.settings.lock().map_err(|error| {
            drop(error.into_inner());
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "Cursor configuration is unavailable after a native failure",
            )
        })
    }
    fn counters(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, Option<Counts>>> {
        self.counts.lock().map_err(|error| {
            drop(error.into_inner());
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "Cursor counters are unavailable after a native failure",
            )
        })
    }
    fn modifying(&self, py: Python<'_>, property: &str) -> PyResult<()> {
        if self.reader.is_closed() {
            Err(errors::client_format(
                py,
                ClientErrorCode::SessionState,
                format_args!(
                    "Cannot modify Cursor.{property} because this cursor is closed or retired. Its saved value remains readable."
                ),
            ))
        } else {
            Ok(())
        }
    }
    fn results(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, Results>> {
        self.results.lock().map_err(|error| {
            drop(error.into_inner());
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "Cursor results are unavailable after a native state failure",
            )
        })
    }
    fn publish_set(&self, py: Python<'_>, set: NativeSet) -> PyResult<()> {
        let completion = set.response.completion();
        let counts = Counts {
            rows: match &set.response {
                Response::Command(ok) => u128::from(ok.affected_rows()),
                Response::Rows(rows) => rows.row_count as u128,
                Response::Counted { rows, .. } => *rows as u128,
            },
            last_id: completion.last_insert_id(),
            warnings: u128::from(completion.warnings()),
        };
        match set.response {
            Response::Rows(rows) => self
                .reader
                .install(py, rows, set.options, set.names_codec)?,
            Response::Command(_) => self.reader.clear_result(py)?,
            Response::Counted { .. } => {
                return Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "A discarded internal result cannot be published",
                ));
            }
        }
        *self.counters(py)? = Some(counts);
        Ok(())
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "one concrete request shares the operation's existing owners and policy"
    )]
    fn receive_request(
        &self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        mut job: Query,
        budget: &mut IoBudget,
        source_rows: std::ops::Range<usize>,
        final_request: bool,
        codec: OutputCodec,
        options: Options,
        collected: &mut Collected,
    ) -> PyResult<()> {
        let request_index = collected.prefix.commands;
        let mut first = None;
        let mut set_index = 0;
        let mut current_codec = Some(codec);
        loop {
            let response = match connection.drive_set(
                py,
                lease,
                &mut job,
                budget,
                CommandRole::UserSql,
            ) {
                Ok(response) => response,
                Err(failure) => {
                    collected.statement_invalidated |= failure.invalidates_statement();
                    let recovery_error = match (first, failure.confirmation()) {
                        (None, Some(confirmation)) => {
                            match collected.first_confirmation(py, confirmation, final_request) {
                                Ok(()) => {
                                    first = Some(confirmation);
                                    None
                                }
                                Err(error) => Some(error),
                            }
                        }
                        _ => None,
                    };
                    collected.total_unknown |= !final_request || first.is_none();
                    let error = failure.record_prefix(
                        py,
                        &mut collected.prefix,
                        source_rows.clone(),
                        first,
                    );
                    if let Some(secondary) = recovery_error {
                        errors::additional(py, &error, secondary, "cursor.first_confirmation");
                    }
                    errors::note_format(
                        py,
                        &error,
                        format_args!(
                            "while receiving request {request_index}, result set {set_index}; statement index is not inferred from result count"
                        ),
                    );
                    return Err(error);
                }
            };
            if first.is_none() {
                first = Some(collected.first_response(py, &response, final_request)?);
            }
            let finished = job.is_finished();
            if finished {
                collected
                    .prefix
                    .record_confirmation(
                        source_rows.clone(),
                        first.ok_or_else(|| {
                            errors::client(
                                py,
                                ClientErrorCode::InternalState,
                                "a completed command has no first result",
                            )
                        })?,
                    )
                    .map_err(|error| errors::wire(py, error))?;
            }
            // The common driver already applies tracked changes. Refresh only
            // when the actual terminator reports one, keeping ordinary rows
            // free from another facts lock while not freezing a whole request.
            let names_codec = (|| {
                if response.completion().status_flags().contains(
                    sqlaero_core::protocol::StatusFlags::SERVER_SESSION_STATE_CHANGED,
                ) {
                    current_codec = connection
                        .native
                        .facts
                        .lock()
                        .map_err(|_| {
                            errors::client(
                                py,
                                ClientErrorCode::InternalState,
                                "The completed result's metadata facts are unavailable",
                            )
                        })?
                        .metadata_codec();
                }
                if matches!(&response, Response::Rows(_)) {
                    current_codec.ok_or_else(|| {
                        errors::client(
                            py,
                            ClientErrorCode::UnsupportedCharset,
                            "The completed result's actual metadata encoding is unknown; the request-entry encoding was not substituted",
                        )
                    })
                } else {
                    Ok(codec)
                }
            })()
            .inspect_err(|_| {
                if !finished {
                    lease.invalidate();
                }
                collected.total_unknown |= !final_request;
            })?;
            let result = collected.chain.push(NativeSet {
                response,
                options,
                names_codec,
                request_index,
                set_index,
            });
            if let Err(error) = result {
                if !job.is_finished() {
                    lease.invalidate();
                }
                collected.total_unknown |= !final_request;
                return Err(output::memory(py, error));
            }
            if finished {
                return Ok(());
            }
            set_index += 1;
            if let Err(error) = crate::control::check(py, budget) {
                lease.invalidate();
                collected.total_unknown |= !final_request;
                return Err(error);
            }
        }
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "a CALL consumes the ordinary operation owners and result policy"
    )]
    fn receive_call(
        &self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        mut flow: crate::call::flow::Flow,
        budget: &mut IoBudget,
        source_rows: std::ops::Range<usize>,
        codec: OutputCodec,
        options: Options,
        collected: &mut Collected,
    ) -> PyResult<()> {
        let request_index = collected.prefix.commands;
        let mut first = None;
        let mut recorded = false;
        let mut set_index = 0;
        loop {
            let response = flow.advance_buffered(py, connection, lease, budget);
            collected.statement_invalidated |= flow.invalidates_statement();
            let recovery = if first.is_none() && flow.call_completed() {
                flow.call_confirmation().map_or(Ok(()), |confirmation| {
                    collected.first_confirmation(py, confirmation, true)?;
                    first = Some(confirmation);
                    Ok(())
                })
            } else {
                Ok(())
            };
            // CALL completion is independent of output SELECT/cleanup. Keep
            // this real fact even if a later private stage or host save fails.
            let recording = if !recorded && flow.call_completed() {
                if let Some(confirmation) = first.or_else(|| flow.call_confirmation()) {
                    collected
                        .prefix
                        .record_confirmation(source_rows.clone(), confirmation)
                        .map_err(|error| errors::wire(py, error))
                        .map(|()| recorded = true)
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };
            let response = match response {
                Ok(response) => {
                    recovery?;
                    recording?;
                    response
                }
                Err(primary) => {
                    if let Err(secondary) = recovery {
                        errors::additional(py, &primary, secondary, "cursor.first_confirmation");
                    }
                    if let Err(secondary) = recording {
                        errors::additional(py, &primary, secondary, "cursor.call_confirmation");
                    }
                    collected.total_unknown |= first.is_none();
                    errors::note_format(
                        py,
                        &primary,
                        format_args!(
                            "while receiving CALL request {request_index}, public result set {set_index}; source rows {}..{}; no CALL request was replayed",
                            source_rows.start, source_rows.end,
                        ),
                    );
                    return Err(primary);
                }
            };
            let Some(response) = response else {
                if !flow.is_finished() || first.is_none() {
                    lease.invalidate();
                    return Err(errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "CALL ended without a complete public response and private finish",
                    ));
                }
                return Ok(());
            };
            if first.is_none() {
                first = Some(collected.first_response(py, &response, true)?);
            }
            let names_codec = if matches!(&response, Response::Rows(_)) {
                flow.metadata_codec().ok_or_else(|| errors::client(
                    py, ClientErrorCode::UnsupportedCharset,
                    "The CALL result's actual metadata encoding is unknown; the entry encoding was not substituted",
                ))
            } else {
                Ok(codec)
            };
            let result = names_codec.and_then(|names_codec| {
                collected
                    .chain
                    .push(NativeSet {
                        response,
                        options,
                        names_codec,
                        request_index,
                        set_index,
                    })
                    .map_err(|error| output::memory(py, error))
            });
            if let Err(error) = result {
                if !flow.synchronized() {
                    lease.invalidate();
                }
                return Err(error);
            }
            set_index = set_index.checked_add(1).ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "CALL result index overflow",
                )
            })?;
            if let Err(error) = crate::control::check(py, budget) {
                if !flow.synchronized() {
                    lease.invalidate();
                }
                return Err(error);
            }
        }
    }

    fn handoff(
        &self,
        py: Python<'_>,
        begun: &mut bool,
        snapshot: &mut Option<ExecutionOutput>,
    ) -> PyResult<()> {
        self.reader.open(py)?;
        if !*begun {
            self.reader.clear_result(py)?;
            self.reader.set_snapshot(py, snapshot.take())?;
            *self.counters(py)? = None;
            let old = std::mem::take(&mut *self.results(py)?);
            drop(old);
            *begun = true;
        }
        Ok(())
    }
    fn resolve_prepared(
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        statement: &mut Option<HeldStatement<'_>>,
        request: &mut binding::Request,
    ) -> PyResult<()> {
        if let Some(template) = request.prepared.take() {
            let slot = &mut statement
                .as_mut()
                .ok_or_else(|| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "A native prepared request has no Cursor statement slot",
                    )
                })?
                .value;
            let id = crate::statement::resolve(py, connection, lease, template, budget, slot)?;
            let slot = request.bytes.get_mut(1..5).ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "The prepared request has no native statement-ID field",
                )
            })?;
            slot.copy_from_slice(&id.to_le_bytes());
        }
        Ok(())
    }

    fn discard_invalid_statement(
        connection: &Connection,
        collected: &Collected,
        statement: &mut Option<HeldStatement<'_>>,
    ) {
        if collected.statement_invalidated || connection.native.is_closed() {
            drop(
                statement
                    .as_mut()
                    .and_then(|statement| statement.value.take()),
            );
        }
    }

    fn run<'py>(
        &self,
        py: Python<'py>,
        sql: &Bound<'_, PyAny>,
        args: Argument<'_>,
        many: &Argument<'_>,
        itemize: &Argument<'_>,
        local_file: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _operation = self.reader.operation(py)?;
        self.reader.open(py)?;
        let connection = self.connection.borrow(py);
        let timeouts = connection.runtime(py)?.timeouts;
        let mut budget = timeouts.operation();
        let sql = sql.cast::<PyString>().map_err(|_| {
            crate::errors::builtin_message::<pyo3::exceptions::PyTypeError>(
                py,
                "sql must be str; already encoded bytes are not accepted",
            )
        })?;
        let many = many
            .0
            .as_ref()
            .map_or(Ok(false), |value| config::boolean(value, "many"))?;
        let itemize = itemize
            .0
            .as_ref()
            .map_or(Ok(true), |value| config::boolean(value, "itemize"))?;
        // The Cursor operation is already protected, but user __fspath__ runs
        // before acquiring the wire. The same original budget then covers
        // native opening, the upload and its actual final server response.
        let local_path = crate::local::path(py, local_file, &budget)?;
        self.reader.open(py)?;
        if local_path.is_some() && (many || self.prepared) {
            return Err(errors::client(
                py,
                ClientErrorCode::UnsupportedCapability,
                "local_file requires one ordinary text LOAD DATA LOCAL INFILE; many/executemany and prepared uploads are not supported",
            ));
        }
        connection.open(py)?;
        let options = self.settings(py)?.options;
        let mut snapshot = self
            .reader
            .format
            .preflight(py, options, connection.output_types())?;
        self.reader.open(py)?;
        connection.open(py)?;
        crate::control::checkpoint(py, Some(&budget))?;
        let mut lease = connection.acquire(py, &mut budget)?;
        let types = connection.types.borrow(py);
        let mut statement = if self.prepared {
            Some(self.hold_statement(py)?)
        } else {
            None
        };
        let mut collected = Collected::default();
        let mut begun = false;
        let mut live: Option<crate::stream::Stream> = None;
        let result = (|| {
            connection.ensure_context(py, &mut lease, &mut budget)?;
            let validate = || {
                self.reader.open(py)?;
                connection.open(py)
            };
            let mut planner = binding::Planner::new(
                sql,
                args.0.as_ref(),
                many,
                itemize,
                if self.prepared {
                    binding::PlanMode::PreparedNative
                } else {
                    binding::PlanMode::Text
                },
                &types,
                &crate::control::Control::new(&budget, &validate),
            )?;
            if local_path.is_some() && planner.is_batch() {
                return Err(errors::client(
                    py,
                    ClientErrorCode::UnsupportedCapability,
                    "local_file cannot be shared across a batch of logical input rows; use a single text LOAD operation",
                ));
            }
            loop {
                crate::control::check(py, &budget)?;
                connection.ensure_context(py, &mut lease, &mut budget)?;
                let (context, ansi, names_codec) = connection.context(py)?;
                let Some(mut request) = planner.next(
                    py,
                    &context,
                    &crate::control::Control::new(&budget, &validate),
                )?
                else {
                    break;
                };
                Self::resolve_prepared(
                    py,
                    &connection,
                    &mut lease,
                    &mut budget,
                    &mut statement,
                    &mut request,
                )?;
                let source = if self.prepared {
                    None
                } else {
                    let (bytes, is_local) =
                        crate::local::statement(py, request.bytes, &context, ansi, &budget)?;
                    request.bytes = bytes;
                    match (is_local, local_path.as_ref()) {
                        (true, Some(path)) if connection.local_infile && request.final_request => {
                            Some(crate::local::open(py, path, &budget)?)
                        }
                        (true, _) => {
                            return Err(errors::client(
                                py,
                                ClientErrorCode::UnsupportedCapability,
                                "LOAD DATA LOCAL INFILE requires connect(local_infile=True) and this single execute call's local_file path; no source was opened and SQL was not sent",
                            ));
                        }
                        (false, Some(_)) => {
                            return Err(errors::client(
                                py,
                                ClientErrorCode::UnsupportedCapability,
                                "local_file is accepted only for one reliably recognized ordinary text LOAD DATA LOCAL INFILE; multi-SQL, special executable comments and other statements are not upload authorizations",
                            ));
                        }
                        (false, None) => None,
                    }
                };
                let job = connection.query_job(py, &mut lease, request.bytes, false)?;
                let job = match source {
                    Some(source) => job
                        .with_local_infile(source)
                        .map_err(|error| errors::query(py, error))?,
                    None => job,
                };
                crate::control::check(py, &budget)?;
                let job = if self.streaming && request.final_request {
                    job.with_streaming()
                        .map_err(|error| errors::query(py, error))?
                } else {
                    job
                };
                self.handoff(py, &mut begun, &mut snapshot)?;
                if self.streaming && request.final_request {
                    let prefix = ConfirmedPrefix {
                        commands: collected.prefix.commands,
                        source_rows: collected.prefix.source_rows,
                        row_count: collected.prefix.row_count,
                        warnings: collected.prefix.warnings,
                        last_insert_id: collected.prefix.last_insert_id,
                    };
                    live = Some(crate::stream::Stream::start(
                        py,
                        &connection,
                        &mut lease,
                        crate::stream::Job::Query(job),
                        budget,
                        options,
                        request.source_rows,
                        prefix,
                        collected.total,
                    )?);
                    break;
                }
                self.receive_request(
                    py,
                    &connection,
                    &mut lease,
                    job,
                    &mut budget,
                    request.source_rows,
                    request.final_request,
                    names_codec,
                    options,
                    &mut collected,
                )?;
            }
            Ok(())
        })();
        Self::discard_invalid_statement(&connection, &collected, &mut statement);
        // Release the actual wire guard before returning a persistent owner or
        // constructing final host values. Only the native token crosses calls.
        drop(lease);
        let result = if !begun {
            result.map(|()| py.None().into_bound(py))
        } else {
            self.publish_execution(
                py,
                &connection,
                statement.as_mut().map(|statement| &mut statement.value),
                Publication {
                    collected,
                    live,
                    result,
                    call_output: None,
                },
            )
        };
        if let Err(error) = &result
            && let Some(path) = &local_path
        {
            errors::note_format(
                py,
                error,
                format_args!(
                    "while executing with authorized local_file source {path:?}; no file contents are included in this diagnostic"
                ),
            );
        }
        result
    }
    fn run_call<'py>(
        &self,
        py: Python<'py>,
        proc_name: &Bound<'_, PyAny>,
        args: Argument<'_>,
        database: Option<&Bound<'_, PyAny>>,
        parameter_modes: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _operation = self.reader.operation(py)?;
        self.reader.open(py)?;
        let connection = self.connection.borrow(py);
        let mut budget = connection.runtime(py)?.timeouts.operation();
        let proc_name = proc_name.cast::<PyString>().map_err(|_| {
            errors::builtin_message::<pyo3::exceptions::PyTypeError>(py, "proc_name must be str")
        })?;
        connection.open(py)?;
        let options = self.settings(py)?.options;
        let mut snapshot = self
            .reader
            .format
            .preflight(py, options, connection.output_types())?;
        self.reader.open(py)?;
        connection.open(py)?;
        crate::control::checkpoint(py, Some(&budget))?;
        let mut lease = connection.acquire(py, &mut budget)?;
        connection.ensure_context(py, &mut lease, &mut budget)?;
        let (context, ansi, names_codec) = connection.context(py)?;
        let prefix = if self.prepared || parameter_modes.is_none_or(|value| value.is_none()) {
            ""
        } else {
            crate::call::slot_prefix(py, &connection)?
        };
        let types = connection.types.borrow(py);
        let validate = || {
            self.reader.open(py)?;
            connection.open(py)
        };
        let mut plan = binding::call::NativeCall::new(
            proc_name,
            args.0.as_ref(),
            database,
            parameter_modes,
            prefix,
            if self.prepared {
                binding::PlanMode::PreparedNative
            } else {
                binding::PlanMode::Text
            },
            &types,
            &context,
            ansi,
            &crate::control::Control::new(&budget, &validate),
        )?;
        drop(types);
        let multi_statements = if !self.prepared && !plan.output_positions.is_empty() {
            connection.native.facts.lock().map_err(|_| errors::client(
                py, ClientErrorCode::InternalState, "Confirmed CALL capabilities are unavailable",
            ))?.multi_statements.ok_or_else(|| errors::client(
                py, ClientErrorCode::SessionState,
                "multi_statements has not been confirmed; no CALL layout was guessed or sent",
            ))?
        } else {
            false
        };
        let call_output = crate::call::Output::new(
            py,
            &plan.output_positions,
            options,
            std::sync::Arc::clone(&connection.native.result_pool),
            connection.result_limit,
        )?;
        let mut statement = if self.prepared {
            Some(self.hold_statement(py)?)
        } else {
            None
        };
        Self::resolve_prepared(
            py,
            &connection,
            &mut lease,
            &mut budget,
            &mut statement,
            &mut plan.call,
        )?;
        let source_rows = plan.call.source_rows.clone();
        let scope = sqlaero_core::memory::Scope::new(
            std::sync::Arc::clone(&connection.native.result_pool),
            connection.result_limit,
        )
        .map_err(|error| output::memory(py, error))?;
        let flow = crate::call::flow::Flow::new(
            py,
            &connection,
            &mut lease,
            plan,
            std::sync::Arc::clone(&call_output),
            crate::call::flow::Policy {
                multi_statements,
                streaming: self.streaming,
                send_limit: context.limit,
            },
            &scope,
            &budget,
        )?;
        crate::control::check(py, &budget)?;
        let mut begun = false;
        self.handoff(py, &mut begun, &mut snapshot)?;
        let mut collected = Collected::default();
        let mut live = None;
        let result = if self.streaming {
            crate::stream::Stream::start(
                py,
                &connection,
                &mut lease,
                crate::stream::Job::Call(flow),
                budget,
                options,
                source_rows,
                ConfirmedPrefix::default(),
                0,
            )
            .map(|mut stream| {
                stream.call_output = Some(std::sync::Arc::clone(&call_output));
                live = Some(stream);
            })
        } else {
            self.receive_call(
                py,
                &connection,
                &mut lease,
                flow,
                &mut budget,
                source_rows,
                names_codec,
                options,
                &mut collected,
            )
        };
        if !self.streaming {
            if result.is_ok() {
                call_output.finish();
            } else {
                call_output.fail();
            }
        }
        Self::discard_invalid_statement(&connection, &collected, &mut statement);
        drop(lease);
        self.publish_execution(
            py,
            &connection,
            statement.as_mut().map(|statement| &mut statement.value),
            Publication {
                collected,
                live,
                result,
                call_output: Some(call_output),
            },
        )
    }

    fn publish_execution<'py>(
        &self,
        py: Python<'py>,
        connection: &Connection,
        statement: Option<&mut Option<crate::statement::Cached>>,
        publication: Publication,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Publication {
            mut collected,
            mut live,
            result,
            call_output,
        } = publication;
        let mut result = result.and_then(|()| {
            if let Some(stream) = &mut live {
                stream.stage_first(py, connection)?;
            }
            Ok(())
        });
        if (live
            .as_ref()
            .is_some_and(|stream| stream.statement_invalidated)
            || connection.native.is_closed())
            && let Some(statement) = statement
        {
            drop(statement.take());
        }
        let first = collected.chain.take_next();
        let publication = if let Some(set) = first {
            self.publish_set(py, set)
        } else if result.is_ok()
            && let Some(stream) = &mut live
        {
            stream
                .advance(py, connection, 1)
                .and_then(|event| self.stream_event(py, stream, event))
        } else {
            Ok(())
        };
        if publication.is_err() {
            // Later sets cannot substitute for an unpublished first set.
            collected.chain = Chain::default();
        }
        // Reattachment and column planning count against the original deadline.
        // A batch may already have published a complete buffered prefix while
        // the last command's Header is pending. Keep that prefix on timeout.
        let publication = publication.and_then(|()| {
            if result.is_ok()
                && let Some(stream) = &live
            {
                crate::control::check(py, &stream.budget)?;
            }
            Ok(())
        });
        if let Err(error) = publication {
            if let Some(stream) = &mut live
                && stream.owns_wire()
            {
                // A purely local prefix publication failure cannot invalidate
                // an already synchronized final command (including CALL's
                // required private stages). Only unread wire work is retired.
                stream.abort(connection);
            }
            match &result {
                Err(primary) => errors::additional(py, primary, error, "cursor.publish_prefix"),
                Ok(()) => result = Err(error),
            }
        }
        let batch = if let Some(stream) = &live {
            stream.batch
        } else {
            (!collected.total_unknown && collected.final_first_known).then_some(collected.total)
        };
        let result = result.and_then(|()| {
            if self.streaming {
                output::optional_count(py, batch)
            } else {
                output::count(py, collected.total)
            }
        });
        if let Err(error) = &result {
            let diagnostic = live.as_ref().map_or_else(
                || collected.prefix.diagnostic(),
                crate::stream::Stream::prefix_diagnostic,
            );
            errors::note(py, error, diagnostic);
        }
        let failure_note = result.as_ref().err().and_then(|error| {
            errors::SavedFailure::capture(py, error)
                .ok()
                .map(std::sync::Arc::new)
        });
        let published = Results {
            pending: collected.chain,
            batch,
            failed: result.is_err(),
            started: true,
            failure_note,
            call_output,
            stream: live,
        };
        drop(self.replace_results(py, published)?);
        result
    }

    // Return displaced owners only after the results guard has been released.
    fn replace_results(&self, py: Python<'_>, mut published: Results) -> PyResult<ReplacedResults> {
        let mut state = self.results(py)?;
        let closed = self.reader.is_closed();
        let rejected = if closed {
            (
                std::mem::take(&mut published.pending),
                published.stream.take(),
                published.failure_note.take(),
            )
        } else {
            if let Some(stream) = &mut published.stream {
                stream.returned();
            }
            (Chain::default(), None, None)
        };
        let previous = std::mem::replace(&mut *state, published);
        drop(state);
        Ok((previous, rejected))
    }
}
impl CursorCore {
    fn decode_option(&self, py: Python<'_>, read: impl FnOnce(Options) -> bool) -> PyResult<bool> {
        Ok(read(self.settings(py)?.options))
    }

    fn set_decode_option(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        name: &str,
        set: impl FnOnce(&mut Options, bool),
    ) -> PyResult<()> {
        let value = config::boolean(value, name)?;
        let _operation = self.reader.operation(py)?;
        self.modifying(py, name)?;
        set(&mut self.settings(py)?.options, value);
        Ok(())
    }

    fn mogrify<'py>(
        &self,
        py: Python<'py>,
        sql: &Bound<'py, PyAny>,
        args: Argument<'py>,
        many: Argument<'_>,
        itemize: Argument<'_>,
    ) -> PyResult<Bound<'py, PyAny>> {
        (|| {
            let connection = self.connection.borrow(py);
            let reference = connection.auxiliary_context(py)?;
            let many = many
                .0
                .as_ref()
                .map_or(Ok(false), |value| config::boolean(value, "many"))?;
            let itemize = itemize
                .0
                .as_ref()
                .map_or(Ok(true), |value| config::boolean(value, "itemize"))?;
            let sql = sql.cast::<PyString>().map_err(|_| {
                errors::builtin_message::<pyo3::exceptions::PyTypeError>(
                    py,
                    "sql must be str; already encoded bytes are not accepted",
                )
            })?;
            let budget = crate::control::Control::unlimited();
            let types = connection.types.borrow(py);
            let mode = if self.prepared {
                binding::PlanMode::PreparedDisplay
            } else {
                binding::PlanMode::Text
            };
            let mut planner =
                binding::Planner::new(sql, args.0.as_ref(), many, itemize, mode, &types, &budget)?;
            let mut first: Option<Bound<'py, PyString>> = None;
            let mut output: Option<Bound<'py, pyo3::types::PyList>> = None;
            while let Some(request) = planner.next(py, &reference.binding, &budget)? {
                let text = request.bytes.get(1..).ok_or_else(|| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "SQL preview produced no command payload",
                    )
                })?;
                let value = binding::display(py, text, reference.binding.codec)?;
                if let Some(output) = &output {
                    output.append(value)?;
                } else if let Some(previous) = first.take() {
                    let list = crate::py_util::list(py, [previous.into_any(), value.into_any()])?;
                    output = Some(list);
                } else {
                    first = Some(value);
                }
                crate::control::check(py, &budget)?;
            }
            match (output, first) {
                (Some(output), _) => Ok(output.into_any()),
                (_, Some(first)) => Ok(first.into_any()),
                _ => Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "SQL preview produced no logical request",
                )),
            }
        })()
        .map_err(|error| errors::at(py, error, "cursor.mogrify"))
    }

    fn execute<'py>(
        &self,
        py: Python<'py>,
        sql: &Bound<'_, PyAny>,
        args: Argument<'_>,
        many: Argument<'_>,
        itemize: Argument<'_>,
        local_file: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.run(py, sql, args, &many, &itemize, local_file)
            .map_err(|error| errors::at(py, error, "cursor.execute"))
    }

    fn callproc<'py>(
        &self,
        py: Python<'py>,
        proc_name: &Bound<'_, PyAny>,
        args: Argument<'_>,
        database: Option<&Bound<'_, PyAny>>,
        parameter_modes: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.run_call(py, proc_name, args, database, parameter_modes)
            .map_err(|error| errors::at(py, error, "cursor.callproc"))
    }

    fn executemany<'py>(
        &self,
        py: Python<'py>,
        sql: &Bound<'_, PyAny>,
        args: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let many = crate::py_util::bool_obj(py, true)?.into_any();
        self.run(
            py,
            sql,
            Argument(Some(args.clone())),
            &Argument(Some(many.clone())),
            &Argument(Some(many)),
            None,
        )
        .map_err(|error| errors::at(py, error, "cursor.executemany"))
    }

    fn nextset(&self, py: Python<'_>) -> PyResult<Option<bool>> {
        let _operation = self.reader.operation(py)?;
        self.reader.open(py)?;
        if !self.results(py)?.started {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Cursor has no result sequence; execute a command before nextset",
            ));
        }
        let next = self.results(py)?.pending.take_next();
        if let Some(set) = next {
            self.reader.end_set(py)?;
            let (request, set_index) = (set.request_index, set.set_index);
            if let Err(error) = self.publish_set(py, set) {
                errors::note_format(
                    py,
                    &error,
                    format_args!(
                        "while publishing request {request}, result set {set_index}; later sets cannot be skipped after this local failure"
                    ),
                );
                if let Err(recording) = self.save_set_failure(py, &error) {
                    errors::additional(py, &error, recording, "cursor.nextset.failure_boundary");
                }
                return Err(errors::at(py, error, "cursor.nextset"));
            }
            return Ok(Some(true));
        }
        if !self.streaming {
            self.reader.end_set(py)?;
        }
        self.check_stream_failure(py)
            .map_err(|error| errors::at(py, error, "cursor.nextset"))?;
        if self.streaming {
            return self
                .next_stream(py)
                .map_err(|error| errors::at(py, error, "cursor.nextset"));
        }
        Ok(None)
    }

    fn batch_row_count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let count = self.results(py)?.batch;
        output::optional_count(py, count)
    }

    fn call_output_params<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let output = self
            .results(py)?
            .call_output
            .as_ref()
            .map(std::sync::Arc::clone);
        let Some(output) = output else {
            return Ok(py.None().into_bound(py));
        };
        if !output.is_ready() {
            return Ok(py.None().into_bound(py));
        }
        if let Some(cached) = output.cached(py) {
            return Ok(cached);
        }
        let _operation = self.reader.operation(py)?;
        // Private CALL output only needs the row decoder. Do not pin the
        // public columnar consumer in the separately cached mapping.
        let snapshot = self.reader.snapshot(py)?;
        let types = if let Some(api) = snapshot.get().numpy_vector() {
            Py::new(
                py,
                self.connection
                    .borrow(py)
                    .output_types()
                    .get()
                    .with_numpy_vector(py, api.clone_ref(py)),
            )?
        } else {
            self.connection.borrow(py).output_types().clone_ref(py)
        };
        output
            .get(py, &types)
            .map_err(|error| errors::at(py, error, "cursor.call_output_params"))
    }

    fn scroll(&self, py: Python<'_>, value: &Bound<'_, PyAny>, mode: &str) -> PyResult<()> {
        if self.streaming {
            self.stream_scroll(py, value, mode)
                .map_err(|error| errors::at(py, error, "cursor.scroll"))
        } else {
            self.reader.scroll(py, value, mode)
        }
    }

    fn fetchone<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if self.streaming {
            self.stream_fetch(py, Some(1), true)
                .map_err(|error| errors::at(py, error, "cursor.fetchone"))
        } else {
            self.reader.fetchone(py)
        }
    }

    fn fetchmany<'py>(
        &self,
        py: Python<'py>,
        size: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if self.streaming {
            let count = self.reader.fetch_size(py, size)?;
            self.stream_fetch(py, Some(count), false)
                .map_err(|error| errors::at(py, error, "cursor.fetchmany"))
        } else {
            self.reader.fetchmany(py, size)
        }
    }

    fn fetchall<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if self.streaming {
            self.stream_fetch(py, None, false)
                .map_err(|error| errors::at(py, error, "cursor.fetchall"))
        } else {
            self.reader.fetchall(py)
        }
    }

    pub(crate) fn close(&self, py: Python<'_>) -> PyResult<()> {
        self.close_with_budget(py, CloseBudget::Standalone)
    }

    fn close_with_budget(&self, py: Python<'_>, budget: CloseBudget<'_>) -> PyResult<()> {
        self.close_cursor(py, budget)
            .map_err(|error| errors::at(py, error, "cursor.close"))
    }

    fn closed(&self) -> bool {
        self.reader.is_closed()
    }

    fn prepared(&self) -> bool {
        self.prepared
    }

    fn arraysize(&self, py: Python<'_>) -> PyResult<Py<PyInt>> {
        let value = self.settings(py)?.arraysize.try_clone(py)?;
        Ok(value.to_python(py)?.unbind())
    }

    fn set_arraysize(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let value = config::positive_integer(value, "arraysize")?;
        let count = match &value {
            SignedInteger::Small(number) => usize::try_from(*number).unwrap_or(usize::MAX),
            SignedInteger::Large { .. } => usize::MAX,
        };
        let _operation = self.reader.operation(py)?;
        self.modifying(py, "arraysize")?;
        self.reader.set_arraysize(py, count)?;
        self.settings(py)?.arraysize = value;
        Ok(())
    }

    fn rowcount<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let rows = self.counters(py)?.as_ref().map(|value| value.rows);
        match rows {
            None => crate::py_util::int_i64(py, -1).map(Bound::into_any),
            Some(rows) => output::count(py, rows),
        }
    }

    fn row_count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let count = self.counters(py)?.as_ref().map(|value| value.rows);
        output::optional_count(py, count)
    }

    fn affected_rows<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.row_count(py)
    }

    fn lastrowid<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let count = self
            .counters(py)?
            .as_ref()
            .and_then(|value| value.last_id)
            .map(u128::from);
        output::optional_count(py, count)
    }

    fn last_row_id<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.lastrowid(py)
    }

    fn warning_count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let count = self.counters(py)?.as_ref().map(|value| value.warnings);
        output::optional_count(py, count)
    }

    fn columns(&self, py: Python<'_>) -> PyResult<Py<metadata::Columns>> {
        self.reader.columns(py)
    }

    fn description<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.reader.description(py)
    }

    fn traverse(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.connection)?;
        self.reader.traverse(&visit)?;
        let state = self
            .results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(snapshot) = &state.failure_note {
            snapshot.traverse(&visit)?;
        }
        if let Some(output) = &state.call_output {
            output.traverse(&visit)?;
        }
        Ok(())
    }

    fn clear(&self) {
        self.reader.clear_snapshot();
        let old = {
            let mut state = self
                .results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.failure_note.take(),
                state.call_output.take(),
                state.stream.take(),
            )
        };
        drop(old);
    }

    fn next_row<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let row = if self.reader.format.provider().is_some() {
            self.reader
                .fetch_size(py, None)
                .and_then(|count| {
                    if self.streaming {
                        self.stream_fetch(py, Some(count), true)
                    } else {
                        self.reader.read(py, Some(count), true)
                    }
                })
                .map_err(|error| errors::at(py, error, "cursor.__next__"))?
        } else {
            self.fetchone(py)?
        };
        if row.is_none() {
            Err(PyStopIteration::new_err(()))
        } else {
            Ok(row)
        }
    }

    fn exit(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        match self.close(py) {
            Ok(()) => Ok(false),
            Err(error) if !value.is_none() => {
                errors::additional(py, &PyErr::from_value(value.clone()), error, "cursor.close");
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

macro_rules! cursor_api {
    ($(($name:ident,$set:ident,$doc:literal)),* $(,)?) => {
        cursor_api!(@impl ArrowCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl SSArrowCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl PandasCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl SSPandasCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl PolarsCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl SSPolarsCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl Cursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl DictCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl SSCursor; $(($name,$set,$doc)),*);
        cursor_api!(@impl SSDictCursor; $(($name,$set,$doc)),*);
    };
    (@impl $class:ident; $(($name:ident,$set:ident,$doc:literal)),* $(,)?) => {
        #[pymethods]
        impl $class {
            /// Preview every complete planned request without sending SQL or advancing results.
            ///
            /// One request returns str. Multiple requests return list[str] in send order,
            /// including automatic VALUES chunks or repeated full templates. The many
            /// flag alone does not determine the shape. Output is never truncated or
            /// joined into extra SQL. Omitted args and explicit None have their usual
            /// execute meanings. Unrepresentable lossless text raises ValueError.
            ///
            /// With prepared=True on the cursor, ordinary parameters use
            /// native parameter validation and wire limits. Displayed SQL length can
            /// differ from the native payload length. Both mogrify() and execute()
            /// reject Geometry locally with NotSupportedError (65551), even inside
            /// an expression.
            /// On MySQL 9.7, mogrify() renders a Vector containing subnormal float32
            /// values as STRING_TO_VECTOR(...) for display only. Do not replay it as
            /// text SQL. execute() sends the Vector as a binary MYSQL_TYPE_VECTOR
            /// parameter. On MySQL 8.4, both methods reject prepared Vector parameters
            /// locally with NotSupportedError (65551).
            ///
            /// Prepared previews can render SQL functions, intervals and CustomEscape
            /// as text, calling the converter once per visited position. Actual prepared
            /// execution rejects a row with structural parameters locally, before
            /// sending that row or invoking any converter for it. With executemany,
            /// earlier rows may already have executed. The transaction determines
            /// whether those rows have been committed.
            ///
            /// The preview captures the latest complete confirmed Connection state
            /// once, including encoding, SQL mode and logical send limit. Busy state,
            /// unread streams, closure and unknown current facts alone do not block it.
            /// It occupies no execution or fetch state and uses no SQL deadlines or
            /// result-memory quotas. Unsafe text-binding context changes within a
            /// request trigger the same local rejection as execute(), including in
            /// readable prepared previews. Later sends may differ if facts change.
            /// A preview does not confirm execution.
            #[pyo3(signature=(sql,args=Argument::default(),*,many=Argument::default(),itemize=Argument::default()))]
            #[pyo3(text_signature="($self, sql, args=..., *, many=False, itemize=True)")]
            fn mogrify<'py>(&self,py:Python<'py>,sql:&Bound<'py,PyAny>,args:Argument<'py>,many:Argument<'_>,itemize:Argument<'_>)->PyResult<Bound<'py,PyAny>> { self.core.mogrify(py, sql, args, many, itemize) }
            $(#[getter] #[doc=$doc]
            fn $name(&self, py: Python<'_>) -> PyResult<bool> {
                self.core.decode_option(py, |options| options.$name)
            }
            #[setter]
            fn $set(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                self.core.set_decode_option(py, value, stringify!($name), |options, value| options.$name = value)
            })*
            /// Execute one SQL operation. SS returns None while a required
            /// first-result count is unknown; this is not execution failure.
            /// SS server routines must keep character_set_results stable within
            /// an unread row result. A detected change raises NotSupportedError
            /// at its real terminator with received count facts preserved;
            /// an unfinished response is retired. Use buffered Cursor/DictCursor
            /// for internal charset changes. Header-time detection and withdrawal
            /// of previously delivered values/metadata cannot be guaranteed.
            /// Omitted args sends original SQL; explicit None binds one NULL.
            /// many/itemize are exact bool and keyword-only. All request chunks
            /// share one deadline. Confirmed prefixes never imply a commit.
            /// In text mode, an actual batch automatically merges approved
            /// INSERT/REPLACE VALUES shapes when their complete original groups
            /// fit the encoded request limit. Other SQL uses the full template
            /// separately for each input row. There is no public merge switch.
            /// For example, VALUES (%s) with rows [(1,), (2,)] can become one
            /// VALUES (1),(2) statement. If capacity permits only two complete
            /// input groups, five groups require 2+2+1 statements; an original
            /// multi-group input is not cut into smaller pieces to make it fit.
            /// Actual grouping determines MySQL's default/expression evaluation,
            /// statement errors and transaction boundaries, result-set count,
            /// warnings and insert IDs. It is not universally equivalent to
            /// executing one statement per source row. Counts do not prove a
            /// commit, and fewer requests alone do not prove a speedup.
            /// Text directives after a statement changing input charset,
            /// sql_mode or time_zone, or after opaque CALL/EXECUTE, fail locally
            /// before the request sends. Run and confirm that statement first,
            /// then bind the next request. Hidden routine mutations are not
            /// predicted by a general SQL interpreter.
            /// Escape validates supported built-in values, approved real
            /// subclasses, containers and optional NumPy/Pandas/Arrow/Polars
            /// inputs. One-dimensional sources follow many/itemize; tables
            /// supply logical rows even when many=False. Providers are not
            /// imported by this API. bytearray and memoryview are rejected.
            /// datetime.time keeps its clock fields and microseconds, ignores
            /// tzinfo and never calls timezone methods; 00:30+01:00 remains
            /// 00:30:00. Aware datetime, in contrast, is normalized to UTC.
            /// Keep args and all nested mutable values unchanged until this
            /// call returns. Each constructed Rust request owns stable bytes;
            /// batch construction does not provide an atomic snapshot of all inputs.
            /// local_file optionally selects one regular local source through
            /// str/Path/PathLike. Upload requires connect(local_infile=True) and
            /// one ordinary text LOAD DATA LOCAL INFILE, without a batch or
            /// prepared mode. The SQL filename is only a protocol label and
            /// never selects the actual file. Rust opens the explicit source
            /// once and uploads only its opening length in bounded chunks.
            /// Keep its contents stable through return. Filesystem calls are
            /// cooperatively checked against the original operation budget;
            /// blocking OS I/O cannot promise a hard interruption deadline.
            /// Native opening errors preserve standard OSError/errno details.
            #[pyo3(signature=(sql,args=Argument::default(),*,many=Argument::default(),itemize=Argument::default(),local_file=None))]
            #[pyo3(text_signature="($self, sql, args=..., *, many=False, itemize=True, local_file=None)")]
            fn execute<'py>(&self,py:Python<'py>,sql:&Bound<'_,PyAny>,args:Argument<'_>,many:Argument<'_>,itemize:Argument<'_>,local_file:Option<&Bound<'_,PyAny>>)->PyResult<Bound<'py,PyAny>> { self.core.execute(py, sql, args, many, itemize, local_file) }
            /// Call one stored procedure using one shared-Escape parameter row.
            /// proc_name and optional database are nonempty raw str identifiers,
            /// quoted separately; NUL is invalid and a dot is not a separator.
            /// Omitted args=() has zero positions; explicit None has one NULL.
            /// Multirow sources are rejected. Keep mutable inputs stable until
            /// return; the input is not rewritten or made into an atomic snapshot.
            /// parameter_modes is keyword-only: None means all IN, otherwise
            /// an exact list/tuple of case-insensitive IN/OUT/INOUT strings has
            /// one entry per position. OUT requires the literal Python None;
            /// another value adapting to SQL NULL is not that placeholder.
            /// INOUT accepts a NULL initial value; None never infers direction.
            /// Mode/count and OUT-value errors fail before target PREPARE/CALL.
            /// MySQL defines the actual signature: it is not queried in advance,
            /// a disagreement may fail after send, and no call is auto-replayed.
            ///
            /// Pure IN, for report(IN year_value, IN month_value):
            ///     cur.callproc('report', (2026, 11))
            /// Buffered IN/OUT/INOUT, for adjust(IN n, OUT result, INOUT counter):
            ///     cur.callproc('adjust', (5, None, 10),
            ///                  parameter_modes=('IN', 'OUT', 'INOUT'))
            ///     outputs = cur.call_output_params  # original keys 1 and 2
            /// Invalid: parameter_modes=('IN',) mismatches that three-value row.
            /// Invalid: (5, 7, 10) with OUT at position 1 must raise ValueError;
            /// use the literal None, not 7 or a non-None NULL-adapting value.
            ///
            /// Buffered calls finish native reception before return and return
            /// the first public result count. SS returns None while that count
            /// is unknown, without forcing full result buffering for outputs.
            /// Only prepared SS callproc declaring OUT/INOUT may look ahead up
            /// to two native rows or the set terminator to identify real OUT.
            /// Ordinary queries, direct execute CALL and no-output calls keep
            /// their header-time return. Finish every public set, including OKs:
            ///     while True:
            ///         if ss.description is not None:
            ///             for row in ss:
            ///                 consume(row)
            ///         if ss.nextset() is None:
            ///             break
            ///     outputs = ss.call_output_params
            /// Explicit close/context/transaction exit may also finish within
            /// the original remaining budget. The getter sends no SQL: None is
            /// unready, {} is confirmed no OUT, and {1: None} is a real NULL.
            ///
            /// Output follows actual server fields and this operation's frozen
            /// Decode options, not a guessed procedure declaration. For example,
            /// a reported nonbinary text OUT '2024-02-29' stays str rather than
            /// date; a binary field stays bytes. decode_json does not parse an
            /// ordinary text field merely because the procedure declared JSON.
            /// Text user-variable assignment may lose declared precision/scale.
            /// With use_decimal=True, an actual decimal payload '12.5' becomes
            /// Decimal('12.5'), not a reconstructed declared Decimal('12.50').
            /// Prepared OUT may retain native date/JSON metadata and then uses
            /// the relevant Decode options. Text output management adds internal
            /// communication; prepared OUT uses no output user-variable bridge.
            /// The _sqlaero_call_ variable namespace is reserved: applications
            /// and routines must not read/write it. This is not isolation from
            /// deliberate access. Clearing slots to NULL neither deletes them
            /// nor promises secure erasure. Cleanup keeps the primary failure
            /// and real execution/transaction facts; it does not replay CALL.
            #[pyo3(signature=(proc_name,args=Argument::default(),*,database=None,parameter_modes=None))]
            #[pyo3(text_signature="($self, proc_name, args=(), *, database=None, parameter_modes=None)")]
            fn callproc<'py>(&self,py:Python<'py>,proc_name:&Bound<'_,PyAny>,args:Argument<'_>,database:Option<&Bound<'_,PyAny>>,parameter_modes:Option<&Bound<'_,PyAny>>)->PyResult<Bound<'py,PyAny>> { self.core.callproc(py, proc_name, args, database, parameter_modes) }
            /// Execute using the same native many=True,itemize=True operation.
            /// Input value and timezone rules are the same as execute().
            /// Text VALUES merging is automatic for approved shapes and limits;
            /// actual grouped/split statements determine defaults, errors,
            /// transaction boundaries, sets, warnings and IDs as execute explains.
            /// Keep args and all nested mutable values unchanged until this
            /// call returns. Each constructed Rust request owns stable bytes;
            /// batch construction does not provide an atomic snapshot of all inputs.
            fn executemany<'py>(&self,py:Python<'py>,sql:&Bound<'_,PyAny>,args:&Bound<'_,PyAny>)->PyResult<Bound<'py,PyAny>> { self.core.executemany(py, sql, args) }
            /// Advance to the next actual result set, discarding unread rows of
            /// the current set. True selects a set; None confirms normal end.
            /// Buffered sets are already native-owned. A stored failure boundary
            /// raises its original cause rather than claiming natural exhaustion.
            fn nextset(&self,py:Python<'_>)->PyResult<Option<bool>> { self.core.nextset(py) }
            /// Reliable sum of each actual request's first result count in this
            /// call, not a count per source row or a sum of every nextset().
            /// Actual zero is 0; None means a required contribution or an
            /// unattempted request is still unknown, not a known prefix subtotal.
            /// Before handoff, local failure keeps the old operation's value.
            /// After handoff, only this call's confirmed contributions count;
            /// a fully known sum survives a later noncontributing-set failure.
            /// Failure does not prove that SQL was unexecuted or uncommitted,
            /// and a count does not prove commit. fetch/nextset may confirm a
            /// missing contribution once, never double-count it. The getter is
            /// local and does not drain or refresh a deadline. Reliable saved
            /// counts remain readable after Cursor/Connection close; unknown
            /// stays None. Keeping counts does not retain whole row buffers.
            #[getter] fn batch_row_count<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>> { self.core.batch_row_count(py) }
            /// Confirmed OUT/INOUT values by original callproc argument position; no I/O.
            ///
            /// None means not ready; a confirmed pure-IN call gives an empty read-only
            /// mapping. A contained None is SQL NULL. Direct execute CALL does not infer
            /// managed outputs. Decode errors retain actual policy failures; valid native
            /// outputs can first materialize after close. Old returned mappings remain
            /// independent after later calls, and reading this property never drains SS.
            /// Successful reads reuse the mapping. Confirmed outputs retain their
            /// execution-time settings and remain readable after failed cleanup.
            /// Even for a columnar CALL, call_output_params uses row decoding and
            /// requires NumPy on first access to a native VECTOR output with
            /// decode_vector=True.
            #[getter] fn call_output_params<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>> { self.core.call_output_params(py) }
            /// Move within the current set; success returns None. value uses
            /// __index__ (bool excluded); mode is relative by default or absolute.
            /// Buffered results allow both directions, including exact EOF;
            /// position 0 is valid for an empty SELECT. Invalid range raises
            /// IndexError, with buffered position unchanged. SS only moves
            /// forward: an unsuccessful skip may already have consumed rows,
            /// so its actual position is retained rather than rolled back.
            /// A protocol exception is preserved. If it returns normally after
            /// retiring this Cursor, navigation raises InterfaceError before a
            /// new position is committed. No replay, nextset or clipping occurs.
            #[pyo3(signature=(value,mode="relative"))]
            fn scroll(&self,py:Python<'_>,value:&Bound<'_,PyAny>,mode:&str)->PyResult<()> { self.core.scroll(py, value, mode) }
            /// Return the next row in this Cursor format, or None when a valid result is exhausted.
            /// Buffered fetching remains valid after its Connection is closed,
            /// as long as this Cursor stays open, and needs no network access.
            /// SS may continue its original response; no SQL is reissued.
            fn fetchone<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>> { self.core.fetchone(py) }
            /// Return at most size rows atomically. size=None uses arraysize (row default 1, columnar default 10_000).
            /// size=0 reads no packets and does not advance. At zero or EOF, row cursors return ()
            /// and columnar cursors return zero rows with the full schema.
            /// Zero preserves the position but still requires a current result.
            /// Failed conversion leaves the complete original position unchanged.
            /// An SS resource error states whether its native response was
            /// safely retained for an explicit smaller fetch or release of
            /// other result owners. No partial batch or fresh deadline is given.
            /// Unsafe receive failures instead retire the incomplete Connection.
            #[pyo3(signature=(size=None))]
            fn fetchmany<'py>(&self,py:Python<'py>,size:Option<&Bound<'py,PyAny>>)->PyResult<Bound<'py,PyAny>> { self.core.fetchmany(py, size) }
            /// Return all remaining rows in this Cursor format atomically.
            /// No SQL is reissued. SS follows fetchmany's explicit safe-resource
            /// continuation rule; failures never return a partial batch.
            fn fetchall<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>> { self.core.fetchall(py) }
            /// Close only this Cursor, retaining readable local metadata,
            /// counters and configuration. SS drains unread data under the
            /// original budget; unsafe cleanup retires its Connection.
            pub(crate) fn close(&self,py:Python<'_>)->PyResult<()> { self.core.close(py) }
            /// True after this Cursor has been permanently retired locally.
            #[getter] fn closed(&self)->bool { self.core.closed() }
            /// Fixed native prepared-execution policy selected at creation.
            /// This is readable after close and does not imply an active handle.
            #[getter] fn prepared(&self)->bool { self.core.prepared() }
            /// Positive fetchmany(None) size. Row cursors default to 1 (PEP 249), columnar cursors to 10_000.
            /// Reduce arraysize for wide rows to fit result_memory_limit and total_result_memory_limit.
            /// Local assignment sends no SQL, never changes existing decode
            /// policy, and fails after this Cursor is closed. Readable after close.
            #[getter] fn arraysize(&self,py:Python<'_>)->PyResult<Py<PyInt>>{ self.core.arraysize(py) }
            #[setter] fn set_arraysize(&self,py:Python<'_>,value:&Bound<'_,PyAny>)->PyResult<()> { self.core.set_arraysize(py, value) }
            /// PEP 249 row count, or -1 if not known. Readable after close.
            #[getter] fn rowcount<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>> { self.core.rowcount(py) }
            /// Actual row count, or None if unknown; alias of affected_rows.
            #[getter] fn row_count<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>>{ self.core.row_count(py) }
            /// Actual affected/result row count, or None if unknown.
            #[getter] fn affected_rows<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>>{ self.core.affected_rows(py) }
            /// Actual current-result insert ID, or None; no ID range is inferred.
            #[getter] fn lastrowid<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>>{ self.core.lastrowid(py) }
            /// Alias of lastrowid, reliably readable after close.
            #[getter] fn last_row_id<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>>{ self.core.last_row_id(py) }
            /// Actual current-result warning count, or None when unknown.
            /// Readable after close; no warning history is accumulated.
            #[getter] fn warning_count<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>>{ self.core.warning_count(py) }
            /// Immutable current-result metadata, available lazily after close.
            #[getter] fn columns(&self,py:Python<'_>)->PyResult<Py<metadata::Columns>>{ self.core.columns(py) }
            /// Seven-field PEP 249 metadata, or None without a row result.
            #[getter] fn description<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>>{ self.core.description(py) }
            fn __traverse__(&self,visit:pyo3::class::PyVisit<'_>)->Result<(),pyo3::class::PyTraverseError>{ self.core.traverse(visit) }
            fn __clear__(&self){ self.core.clear() }
            /// Iterate one row at a time or in columnar batches of up to arraysize rows until StopIteration.
            fn _cursor_iter(slf:PyRef<'_,Self>)->PyRef<'_,Self>{slf}
            /// Iterate one row at a time or in columnar batches of up to arraysize rows until StopIteration.
            fn _cursor_next<'py>(&self,py:Python<'py>)->PyResult<Bound<'py,PyAny>> { self.core.next_row(py) }
            fn __enter__<'py>(slf:PyRef<'py,Self>,py:Python<'py>)->PyResult<PyRef<'py,Self>>{slf.core.reader.open(py)?;Ok(slf)}
            fn __exit__(&self,py:Python<'_>,_typ:&Bound<'_,PyAny>,value:&Bound<'_,PyAny>,_traceback:&Bound<'_,PyAny>)->PyResult<bool>{ self.core.exit(py, value) }
        }
    }
}
cursor_api! {
    (decode_json,set_decode_json,"Default False. Row cursors return JSON text as str. True parses JSON fields into Python values. Malformed, incomplete or out-of-range JSON raises DataError without text fallback. TEXT is unaffected. All columnar cursors reject decode_json=True with NotSupportedError before sending SQL. Use decode_json=False for UTF-8 string columns or a row cursor for Python objects. SQL NULL remains None in rows and null in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_geometry,set_decode_geometry,"Default False returns GEOMETRY as bytes in rows and binary in columns. True returns a read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary> in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_vector,set_decode_vector,"Default False returns VECTOR as bytes in rows and binary in columns. True returns a read-only 1D numpy.ndarray[float32] in rows and checks NumPy before sending SQL. Columnar output uses Arrow list<float32> without requiring NumPy. Even for a columnar CALL, call_output_params uses row decoding and requires NumPy on first access to a native VECTOR output with decode_vector=True.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_set,set_decode_set,"Default False returns SET text. With True, row cursors return an ordered tuple[str, ...] and columnar cursors return ordered list[str] values (Arrow list<utf8>). An empty raw SET field yields () in rows or [] in columns. Only comma-delimited empty members are preserved. SQL NULL remains None in rows and null in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_bit,set_decode_bit,"Default False preserves exact BIT bytes including leading zeros (bytes in rows, binary in columns). True interprets BIT as unsigned big-endian integers (int in rows, uint64 in columnar output), never bool. Invalid BIT contents raise DataError. SQL NULL remains None in rows and null in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (use_decimal,set_use_decimal,"Default True returns exact decimal.Decimal values in rows. Exact columnar output requires reliable precision and scale and uses Decimal128 up to precision 38 or Decimal256 up to 76. Polars cannot represent Decimal256. False uses correctly rounded binary64 (float in rows, float64 in columns), potentially losing precision. Invalid or non-finite values raise DataError. SQL NULL remains None in rows and null in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (use_timedelta,set_use_timedelta,"Default True returns MySQL TIME as datetime.timedelta in rows or duration[us] in columnar output, including negative and multi-day durations. With False, rows return datetime.time, Arrow and pandas use time64[us], and Polars uses Time (nanosecond storage, microsecond input precision). In this mode, negative values and durations of at least 24 hours raise DataError. SQL NULL remains None in rows and null in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_text_strict,set_decode_text_strict,"Default True raises UnicodeDecodeError for invalid text bytes in rows. False preserves undecodable bytes in rows through surrogateescape without replacement characters. All columnar text must be valid UTF-8 after decoding. Invalid text raises a decoding error even with False, with no surrogateescape fallback. Use CAST(... AS BINARY) for raw bytes. Binary fields and input encoding are unaffected. SQL NULL remains None in rows and null in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_date_strict,set_decode_date_strict,"Default True raises DataError for zero or unrepresentable DATE/DATETIME values. With False, row cursors return str for these dates. Text protocol preserves the received spelling. Binary protocol formats the components using the reported fractional precision (e.g. '0000-00-00 00:00:00.000000' at precision 6). Inconsistent precision or components outside the canonical display format raise DataError. Malformed wire values still raise protocol errors. Valid row values retain date/datetime types. All columnar cursors strictly validate calendar dates and raise DataError for zero or unrepresentable dates without string fallback. Use CAST(... AS CHAR) for text or CAST(... AS BINARY) for bytes. TIME follows use_timedelta. SQL NULL remains None in rows and null in columns.\n\nThe initial value is copied from Connection. Changes apply only to subsequent executions; existing results keep their execution-time snapshot. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        connection::tests::connected_pair,
        stream::{Job, Stream},
    };
    use pyo3::exceptions::PyValueError;

    fn slow_preflight(action: &str) -> PyResult<()> {
        use pyo3::types::PyDict;
        use std::io::{Read, Write};

        Python::initialize();
        Python::attach(|py| {
            let (owner, mut peer) = connected_pair(py);
            let globals = PyDict::new(py);
            let module = PyModule::new(py, "preflight_native")?;
            crate::_sqlaero(&module)?;
            globals.set_item("m", module)?;
            globals.set_item("conn", owner.bind(py))?;
            globals.set_item("action", action)?;
            globals.set_item("use_polars", crate::providers::skip_missing_pyarrow(py)?)?;
            assert!(owner.borrow(py).native.defer_statement(99));
            py.run(
                cr#"
import importlib.util, sys, time
if use_polars:
    import polars as provider
    cls = m.PolarsCursor
else:
    import pyarrow as provider
    cls = m.ArrowCursor
package = provider.__name__
cur = conn.cursor(cls)
tx = conn.transaction(cls)
run = dict(transaction=tx.__enter__, execute=lambda: cur.execute('SELECT 1'),
           executemany=lambda: cur.executemany('SELECT %s', [(1,)]),
           callproc=lambda: cur.callproc('p'))[action]

class SlowProvider:
    def find_spec(self, fullname, path, target=None):
        if fullname == package:
            return importlib.util.spec_from_loader(fullname, self)
    def create_module(self, spec):
        return None
    def exec_module(self, module):
        self.called = True
        time.sleep(0.05)
        if expected is ModuleNotFoundError:
            raise ModuleNotFoundError(name=package)
        module.__version__ = '0.1.0' if expected is m.NotSupportedError else provider.__version__
        if use_polars:
            module.DataFrame = provider.DataFrame
        else:
            module.Table = provider.Table
            module.RecordBatchReader = provider.RecordBatchReader

hook = SlowProvider()
conn.operation_timeout = 0.02
sys.meta_path.insert(0, hook)
try:
    for expected in (ModuleNotFoundError, m.NotSupportedError, m.OperationalTimeoutError):
        hook.called = False
        sys.modules.pop(package, None)
        try:
            run()
        except expected as error:
            assert type(error) is expected and hook.called, repr(error)
            if expected is m.OperationalTimeoutError:
                assert error.code == 65544, repr(error)
        else:
            raise AssertionError(action)
        assert not conn.closed, (action, expected)
finally:
    sys.meta_path.remove(hook)
    sys.modules[package] = provider
conn.operation_timeout = 2
"#,
                Some(&globals),
                None,
            )?;
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            peer.set_nonblocking(false).unwrap();
            // Retry the same context. The deferred CLOSE must precede BEGIN.
            peer.write_all(b"\x07\0\0\x01\0\0\0\x03\0\0\0\x07\0\0\x01\0\0\0\x02\0\0\0")
                .unwrap();
            py.run(c"with tx as c: assert type(c) is cls", Some(&globals), None)?;
            let expected = b"\x05\0\0\0\x19\x63\0\0\0\x12\0\0\0\x03START TRANSACTION\x1f\0\0\0\x03COMMIT AND NO CHAIN NO RELEASE";
            let mut sent = [0; 66];
            peer.read_exact(&mut sent).unwrap();
            assert_eq!(&sent, expected);
            Ok(())
        })
    }

    #[test]
    fn columnar_preflight_transaction() -> PyResult<()> {
        slow_preflight("transaction")
    }

    #[test]
    fn columnar_preflight_execute() -> PyResult<()> {
        slow_preflight("execute")
    }

    #[test]
    fn columnar_preflight_executemany() -> PyResult<()> {
        slow_preflight("executemany")
    }

    #[test]
    fn columnar_preflight_callproc() -> PyResult<()> {
        slow_preflight("callproc")
    }

    #[test]
    fn columnar_iteration_stage_and_eof() -> PyResult<()> {
        use std::io::Write;
        Python::initialize();
        Python::attach(|py| {
            crate::_sqlaero(&PyModule::new(py, "iteration_native")?)?;
            let classes = if crate::providers::skip_missing_pyarrow(py)? {
                [
                    py.get_type::<PolarsCursor>(),
                    py.get_type::<SSPolarsCursor>(),
                ]
            } else {
                [py.get_type::<ArrowCursor>(), py.get_type::<SSArrowCursor>()]
            };
            for class in classes {
                let (owner, mut peer) = connected_pair(py);
                let c = owner.bind(py).call_method1("cursor", (class,))?;
                let next = py.import("builtins")?.getattr("next")?;
                for closed in [false, true] {
                    if closed {
                        // A complete, empty row set has metadata and two EOF packets.
                        let packets: &[&[u8]] = &[
                            b"\x01",
                            b"\x03def\x02db\x01t\x01t\x01x\x01x\x0c?\x00\xff\x00\x00\x00\x03\x00\x00\x00\x00\x00",
                            b"\xfe\0\0\x02\0",
                            b"\xfe\0\0\x02\0",
                        ];
                        for (index, payload) in packets.iter().enumerate() {
                            peer.write_all(&[payload.len() as u8, 0, 0, index as u8 + 1])
                                .unwrap();
                            peer.write_all(payload).unwrap();
                        }
                        c.call_method1("execute", ("SELECT 1 WHERE FALSE",))?;
                        assert!(
                            next.call1((&c,))
                                .unwrap_err()
                                .is_instance_of::<PyStopIteration>(py)
                        );
                        c.call_method0("close")?;
                    }
                    let error = next.call1((&c,)).unwrap_err();
                    assert!(
                        error
                            .value(py)
                            .getattr("error_info")?
                            .getattr("stage")?
                            .eq("cursor.__next__")?,
                        "{error}"
                    );
                }
            }
            Ok(())
        })
    }

    #[test]
    fn columnar_time_units_match_provider_storage() -> PyResult<()> {
        use std::io::Write;

        // Keep pandas out of the parent interpreter for the Arrow cold-import tests.
        if !crate::in_fresh_process(
            "cursor::tests::columnar_time_units_match_provider_storage",
            "columnar_time_units",
        ) {
            return Ok(());
        }
        Python::initialize();
        Python::attach(|py| {
            crate::_sqlaero(&PyModule::new(py, "time_native")?)?;
            let (owner, mut peer) =
                crate::connection::tests::connected_pair_with_limit(py, 1 << 20);
            let globals = pyo3::types::PyDict::new(py);
            globals.set_item("conn", owner.bind(py))?;
            let skip_arrow = crate::providers::skip_missing_pyarrow(py)?;
            globals.set_item("skip_arrow", skip_arrow)?;
            // One TIME(6) field and one value for each provider, mode and option.
            let packets: &[&[u8]] = &[
                b"\x01",
                b"\x03def\x02db\x01t\x01t\x01x\x01x\x0c?\0\x11\0\0\0\x0b\0\0\x06\0\0",
                b"\xfe\0\0\x02\0",
                b"\x0f12:34:56.123456",
                b"\xfe\0\0\x02\0",
            ];
            for _ in 0..if skip_arrow { 4 } else { 12 } {
                for (index, payload) in packets.iter().enumerate() {
                    peer.write_all(&[payload.len() as u8, 0, 0, index as u8 + 1])
                        .unwrap();
                    peer.write_all(payload).unwrap();
                }
            }
            py.run(
                cr#"
from datetime import time, timedelta
import polars as pl
if skip_arrow:
    selectors = (pl.DataFrame,)
else:
    import pandas as pd, pyarrow as pa
    selectors = (pa.Table, pd.DataFrame, pl.DataFrame)

for streaming in (False, True):
    for duration in (False, True):
        expected = timedelta(microseconds=45_296_123_456) if duration else time(12, 34, 56, 123456)
        if not skip_arrow:
            arrow_type = pa.duration("us") if duration else pa.time64("us")
        for selector in selectors:
            with conn.cursor(selector, streaming=streaming) as cur:
                cur.use_timedelta = duration
                cur.execute("SELECT CAST('12:34:56.123456' AS TIME(6))")
                batch = next(cur)
                if not skip_arrow and selector is pa.Table:
                    assert batch.schema.types[0] == arrow_type
                    assert batch.column(0)[0].as_py() == expected
                elif not skip_arrow and selector is pd.DataFrame:
                    assert batch.dtypes.iloc[0].pyarrow_dtype == arrow_type
                    assert batch.iloc[0, 0] == expected
                else:
                    assert batch.item() == expected
                    assert batch.dtypes[0] == (pl.Duration("us") if duration else pl.Time)
                    assert batch.to_series().cast(pl.Int64).item() == (
                        45_296_123_456 if duration else 45_296_123_456_000
                    )
                    if not skip_arrow:
                        assert batch.to_arrow().schema.types[0] == (
                            pa.duration("us") if duration else pa.time64("ns")
                        )
"#,
                Some(&globals),
                None,
            )
        })
    }

    #[test]
    fn columnar_public_docs_match_stubs() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let globals = pyo3::types::PyDict::new(py);
            let module = PyModule::new(py, "docs_native")?;
            crate::_sqlaero(&module)?;
            globals.set_item("m", module)?;
            globals.set_item("stub", include_str!("../../../python/sqlaero/_sqlaero.pyi"))?;
            py.run(cr#"
import ast
classes = {n.name: n for n in ast.parse(stub).body if isinstance(n, ast.ClassDef)}
def check(obj, node, words):
    doc = ' '.join(obj.__doc__.split())
    assert all(word in doc for word in words), (node.name, doc)
    assert doc == ' '.join(ast.get_docstring(node).split()), (node.name, doc)
for cls in (m.Connection, m.Cursor):
    check(cls, classes[cls.__name__], ('Cursor',))
for cls in (m.Connection, m.Cursor, m.ArrowCursor, m.SSArrowCursor):
    base = classes['Connection' if cls is m.Connection else '_CursorCore']
    for key in ('decode_json','decode_set','decode_bit','decode_date_strict',
                'decode_text_strict','use_decimal','use_timedelta'):
        check(getattr(cls, key), next(n for n in base.body if getattr(n,'name',None)==key),
              ('Default', 'True', 'False', 'columnar'))
    doc = ' '.join(cls.use_timedelta.__doc__.split())
    assert 'Arrow and pandas use time64[us]' in doc, doc
    assert 'Polars uses Time (nanosecond storage, microsecond input precision)' in doc, doc
for key in ('cursor','transaction'):
    check(getattr(m.Connection,key), next(n for n in classes['Connection'].body if getattr(n,'name',None)==key),
          ('pyarrow.Table','pandas.DataFrame','polars.DataFrame','streaming','prepared'))
for name in ('ArrowCursor','PandasCursor','PolarsCursor'):
    for prefix in ('','SS'):
        check(getattr(m,prefix+name), classes[prefix+name], ('arraysize','schema','decode_json=False'))
"#,Some(&globals),None)
        })
    }

    #[test]
    fn expired_ready_stream_event_only_retires_unsynchronized_wire() {
        use sqlaero_core::transport::deadline::TimeoutKind;
        use std::{io::Write, time::Duration};

        Python::initialize();
        Python::attach(|py| {
            for synchronized in [false, true] {
                let (owner, mut peer) = connected_pair(py);
                let connection = owner.borrow(py);
                let cursor = CursorCore::with_format(
                    owner.clone_ref(py),
                    connection.output_types().clone_ref(py),
                    Options::default(),
                    CursorFormat::Tuple,
                    true,
                    false,
                );
                let mut lease = connection.native.try_command().unwrap();
                let job = connection
                    .query_job(py, &mut lease, b"\x03SELECT 1".to_vec(), false)
                    .unwrap();
                let mut stream = Stream::start(
                    py,
                    &connection,
                    &mut lease,
                    Job::Query(job.with_streaming().unwrap()),
                    connection.runtime(py).unwrap().timeouts.operation(),
                    Options::default(),
                    0..1,
                    ConfirmedPrefix::default(),
                    0,
                )
                .unwrap();
                drop(lease);
                let packets: &[&[u8]] = if synchronized {
                    &[b"\x00\x05\x0b\x02\x00\x02\x00"]
                } else {
                    &[
                        b"\x01",
                        b"\x03def\x02db\x01t\x01t\x01x\x01x\x0c?\x00\xff\x00\x00\x00\x03\x00\x00\x00\x00\x00",
                        b"\xfe\x00\x00\x02\x00",
                    ]
                };
                for (index, payload) in packets.iter().enumerate() {
                    peer.write_all(&[payload.len() as u8, 0, 0, index as u8 + 1])
                        .unwrap();
                    peer.write_all(payload).unwrap();
                }
                let event = stream.advance(py, &connection, 1).unwrap();
                assert_eq!(stream.finished(), synchronized);
                assert_eq!(
                    matches!(
                        event.value,
                        sqlaero_core::result::text::StreamEvent::Header(_)
                    ),
                    !synchronized
                );
                stream.pending = Some(event);
                stream.budget =
                    IoBudget::new(TimeoutKind::Operation, Some(Duration::ZERO), None, None);
                let error = cursor
                    .publish_execution(
                        py,
                        &connection,
                        None,
                        Publication {
                            collected: Collected::default(),
                            live: Some(stream),
                            result: Ok(()),
                            call_output: None,
                        },
                    )
                    .unwrap_err();
                assert!(
                    error.is_instance_of::<errors::OperationalTimeoutError>(py),
                    "{error}"
                );
                let notes = error
                    .value(py)
                    .getattr("__notes__")
                    .unwrap()
                    .extract::<Vec<String>>()
                    .unwrap();
                let expected = if synchronized {
                    "confirmed 1 commands covering source rows 0..1; actual cumulative row count 5, warnings 2, final insert ID Some(11); confirmation does not imply transaction commit"
                } else {
                    "confirmed 0 commands covering source rows 0..0; actual cumulative row count 0, warnings 0, final insert ID None; confirmation does not imply transaction commit"
                };
                assert_eq!(notes, [expected]);
                assert_eq!(connection.native.is_closed(), !synchronized);
                assert_eq!(connection.native.try_command().is_ok(), synchronized);
            }
        });
    }

    #[test]
    fn retired_cursor_rejects_stream_owner_and_failure_publication() {
        Python::initialize();
        Python::attach(|py| {
            let (owner, _peer) = connected_pair(py);
            let connection = owner.borrow(py);
            let cursor = CursorCore::with_format(
                owner.clone_ref(py),
                connection.output_types().clone_ref(py),
                Options::default(),
                CursorFormat::Tuple,
                true,
                false,
            );
            let mut lease = connection.native.try_command().unwrap();
            let job = connection
                .query_job(py, &mut lease, b"\x03SELECT 1".to_vec(), false)
                .unwrap();
            let stream = Stream::start(
                py,
                &connection,
                &mut lease,
                Job::Query(job),
                connection.runtime(py).unwrap().timeouts.operation(),
                Options::default(),
                0..1,
                ConfirmedPrefix::default(),
                0,
            )
            .unwrap();
            drop(lease);
            std::thread::scope(|scope| scope.spawn(|| cursor.retire()).join().unwrap());
            assert!(!connection.native.is_closed());
            let failure = errors::builtin_message::<PyValueError>(py, "execution failure");
            let error = cursor
                .publish_execution(
                    py,
                    &connection,
                    None,
                    Publication {
                        collected: Collected::default(),
                        live: Some(stream),
                        result: Err(failure.clone_ref(py)),
                        call_output: None,
                    },
                )
                .unwrap_err();
            assert!(error.value(py).is(failure.value(py)));
            assert!(connection.native.is_closed());
            cursor.save_set_failure(py, &failure).unwrap();
            let state = cursor.results(py).unwrap();
            assert!(state.stream.is_none());
            assert!(state.failure_note.is_none());
        });
    }

    #[test]
    fn retirement_wins_while_publication_waits_for_results_lock() {
        use sqlaero_core::{
            memory::{Pool, Scope},
            protocol::{
                CapabilityFlags,
                packets::{OkKind, ok},
            },
            result::text::Completion,
        };
        use std::{
            sync::{Arc, mpsc},
            time::{Duration, Instant},
        };

        Python::initialize();
        Python::attach(|py| {
            let (owner, _peer) = connected_pair(py);
            let connection = owner.borrow(py);
            let cursor = CursorCore::with_format(
                owner.clone_ref(py),
                connection.output_types().clone_ref(py),
                Options::default(),
                CursorFormat::Tuple,
                true,
                false,
            );
            let mut lease = connection.native.try_command().unwrap();
            let job = connection
                .query_job(py, &mut lease, b"\x03SELECT 1".to_vec(), false)
                .unwrap();
            let stream = Stream::start(
                py,
                &connection,
                &mut lease,
                Job::Query(job),
                connection.runtime(py).unwrap().timeouts.operation(),
                Options::default(),
                0..1,
                ConfirmedPrefix::default(),
                0,
            )
            .unwrap();
            drop(lease);
            let native = Arc::clone(&connection.native);
            let pool = Pool::new(4096);
            let scope = Scope::new(Arc::clone(&pool), 4096).unwrap();
            let packet = ok(
                &[0, 0, 0, 2, 0, 0, 0],
                CapabilityFlags::CLIENT_PROTOCOL_41,
                OkKind::Command,
            )
            .unwrap();
            let mut pending = Chain::default();
            let baseline = pool.used();
            pending
                .push(NativeSet {
                    response: Response::Command(Completion::new(packet, &scope).unwrap()),
                    options: Options::default(),
                    names_codec: OutputCodec::utf8(),
                    request_index: 0,
                    set_index: 1,
                })
                .unwrap();
            let failure = errors::builtin_message::<PyValueError>(py, "publication failed");
            let snapshot = Arc::new(errors::SavedFailure::capture(py, &failure).unwrap());
            let weak_snapshot = Arc::downgrade(&snapshot);
            let publication = Results {
                pending,
                stream: Some(stream),
                failure_note: Some(snapshot),
                ..Results::default()
            };
            py.detach(|| {
                std::thread::scope(|threads| {
                    let guard = cursor.results.lock().unwrap();
                    let (publishing, announced) = mpsc::sync_channel(0);
                    let cursor = &cursor;
                    let publish = threads.spawn(move || {
                        Python::attach(|py| {
                            publishing.send(()).unwrap();
                            cursor.replace_results(py, publication).unwrap()
                        })
                    });
                    announced.recv_timeout(Duration::from_secs(5)).unwrap();
                    let retire = threads.spawn(move || cursor.retire());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !cursor.reader.is_closed() {
                        assert!(
                            Instant::now() < deadline,
                            "reader retirement did not reach results lock"
                        );
                        std::thread::yield_now();
                    }
                    drop(guard);
                    let displaced = publish.join().unwrap();
                    retire.join().unwrap();
                    {
                        let mut state = cursor.results.try_lock().unwrap();
                        assert!(state.pending.take_next().is_none());
                        assert!(state.stream.is_none() && state.failure_note.is_none());
                        assert!(pool.used() > baseline);
                        assert!(!native.is_closed());
                        assert!(weak_snapshot.upgrade().is_some());
                    }
                    drop(displaced);
                    assert_eq!(pool.used(), baseline);
                    assert!(native.is_closed());
                    assert!(weak_snapshot.upgrade().is_none());
                });
            });
        });
    }
}
