//! Checked text results with owned paged storage and allocation-bound quotas.

use crate::memory::{Buffer, MemoryError, Pool, Reservation, Scope};
use crate::protocol::framing::{MAX_FRAME_PAYLOAD, WireError};
use crate::protocol::lenenc;
use crate::protocol::packets::{self, OkKind};
use mysql_common::constants::{CapabilityFlags, ColumnFlags, StatusFlags};
use mysql_common::packets::{OkPacket, ServerError, SqlState};
use std::mem::size_of;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
struct LabelSpan {
    start: usize,
    end: usize,
}

/// NULL or a page-relative span in one row chunk.
#[derive(Debug, Clone, Copy)]
pub struct Cell {
    start: u32,
    end: u32,
}
impl Cell {
    /// A protocol NULL without a borrow or sentinel data byte in row storage.
    #[must_use]
    pub const fn null() -> Self {
        Self {
            start: u32::MAX,
            end: 0,
        }
    }

    /// Construct a field span relative to its owned raw row storage.
    ///
    /// # Errors
    /// Rejects an inverted range or the reserved NULL offset. `get` additionally
    /// validates the range against the actual owner before every borrow.
    pub fn range(start: usize, end: usize) -> Result<Self, WireError> {
        if start >= u32::MAX as usize || end < start || end > u32::MAX as usize {
            return Err(WireError::Malformed("invalid owned field range"));
        }
        Ok(Self {
            start: start as u32,
            end: end as u32,
        })
    }

    /// Borrow a checked field; protocol NULL remains distinct from empty bytes.
    ///
    /// # Errors
    /// Returns an invalid ownership/range failure, never an unchecked pointer.
    #[inline(always)]
    pub fn get(self, storage: &[u8]) -> Result<Option<&[u8]>, WireError> {
        if self.start == u32::MAX {
            Ok(None)
        } else {
            storage
                .get(self.start as usize..self.end as usize)
                .map(Some)
                .ok_or(WireError::Malformed(
                    "field range does not belong to this result storage",
                ))
        }
    }
}

/// One actual protocol column, using spans of its metadata owner's bytes.
#[derive(Debug, Clone, Copy)]
pub struct Column {
    labels: [LabelSpan; 6],
    /// Raw MySQL type byte; unknown future types remain observable.
    pub type_code: u8,
    /// Actual protocol collation ID, not a guessed client codec.
    pub collation_id: u16,
    /// Server-declared display byte length, not a measured value length.
    pub column_length: u32,
    /// Raw MySQL column flags.
    pub flags: u16,
    /// Raw protocol decimals/fractional-second marker.
    pub decimals: u8,
}

/// The six protocol labels, in their actual wire order.
#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Label {
    /// Protocol catalog, normally def.
    Catalog,
    /// Source schema/database.
    Database,
    /// Query-visible table name or alias.
    Table,
    /// Original physical table name.
    OriginalTable,
    /// Query-visible column name or AS label.
    Name,
    /// Original source column name.
    OriginalName,
}

impl Column {
    /// Actual known protocol type name, without guessing the original DDL.
    #[must_use]
    pub fn type_name(&self) -> Option<&'static str> {
        Some(match self.type_code {
            0 => "DECIMAL",
            1 => "TINY",
            2 => "SHORT",
            3 => "LONG",
            4 => "FLOAT",
            5 => "DOUBLE",
            6 => "NULL",
            7 => "TIMESTAMP",
            8 => "LONGLONG",
            9 => "INT24",
            10 => "DATE",
            11 => "TIME",
            12 => "DATETIME",
            13 => "YEAR",
            14 => "NEWDATE",
            15 => "VARCHAR",
            16 => "BIT",
            17 => "TIMESTAMP2",
            18 => "DATETIME2",
            19 => "TIME2",
            20 => "TYPED_ARRAY",
            242 => "VECTOR",
            245 => "JSON",
            246 => "NEWDECIMAL",
            247 => "ENUM",
            248 => "SET",
            249 => "TINY_BLOB",
            250 => "MEDIUM_BLOB",
            251 => "LONG_BLOB",
            252 => "BLOB",
            253 => "VAR_STRING",
            254 => "STRING",
            255 => "GEOMETRY",
            _ => return None,
        })
    }
    /// Whether the protocol type has numeric signedness/display semantics.
    #[must_use]
    pub fn numeric(&self) -> bool {
        matches!(self.type_code, 0..=5 | 8 | 9 | 13 | 246)
    }
    /// Nullability reported by the server.
    #[must_use]
    pub fn is_nullable(&self) -> bool {
        self.flags & ColumnFlags::NOT_NULL_FLAG.bits() == 0
    }
    /// Reported auto-increment attribute.
    #[must_use]
    pub fn is_auto_increment(&self) -> bool {
        self.flags & ColumnFlags::AUTO_INCREMENT_FLAG.bits() != 0
    }
    /// Reported primary key membership.
    #[must_use]
    pub fn is_primary_key_part(&self) -> bool {
        self.flags & ColumnFlags::PRI_KEY_FLAG.bits() != 0
    }
    /// Reported unique index membership.
    #[must_use]
    pub fn is_unique_key_part(&self) -> bool {
        self.flags & ColumnFlags::UNIQUE_KEY_FLAG.bits() != 0
    }
    /// Reported non-unique index membership.
    #[must_use]
    pub fn is_non_unique_key_part(&self) -> bool {
        self.flags & ColumnFlags::MULTIPLE_KEY_FLAG.bits() != 0
    }
    /// Applicable unsigned flag; the raw flags remain separately observable.
    #[must_use]
    pub fn is_unsigned(&self) -> bool {
        self.numeric() && self.flags & ColumnFlags::UNSIGNED_FLAG.bits() != 0
    }
    /// Applicable legacy zero-fill flag.
    #[must_use]
    pub fn is_zerofill(&self) -> bool {
        self.numeric() && self.flags & ColumnFlags::ZEROFILL_FLAG.bits() != 0
    }
    /// Actual ENUM type/flag, without assuming one-character values.
    #[must_use]
    pub fn is_enum(&self) -> bool {
        self.type_code == 247 || self.flags & ColumnFlags::ENUM_FLAG.bits() != 0
    }
    /// Actual SET type/flag, without inferring its schema members.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.type_code == 248 || self.flags & ColumnFlags::SET_FLAG.bits() != 0
    }
    /// Binary string family under binary encoding, excluding ENUM/SET and the
    /// unrelated BINARY_FLAG on numeric or textual binary-collation columns.
    #[must_use]
    pub fn is_binary_string(&self) -> bool {
        matches!(self.type_code, 15 | 249..=254)
            && self.collation_id == 63
            && !self.is_enum()
            && !self.is_set()
    }
    /// Reliable numeric scale; special floating markers are not decimal digits.
    #[must_use]
    pub fn scale(&self) -> Option<u8> {
        match self.type_code {
            1..=3 | 8 | 9 | 13 => Some(0),
            0 | 246 if self.decimals <= 65 => Some(self.decimals),
            4 | 5 if self.decimals <= 30 => Some(self.decimals),
            _ => None,
        }
    }
    /// Decimal precision after subtracting actual sign and decimal-point slots.
    /// Integer display widths and FLOAT/DOUBLE do not establish precision.
    #[must_use]
    pub fn precision(&self) -> Option<u32> {
        if !matches!(self.type_code, 0 | 246) {
            return None;
        }
        let scale = u32::from(self.scale()?);
        let precision = self
            .column_length
            .checked_sub(u32::from(!self.is_unsigned()) + u32::from(scale != 0))?;
        (precision > 0 && precision <= 65 && scale <= precision).then_some(precision)
    }
    /// Decimal schema for fixed-point columnar output, including wider expressions.
    #[must_use]
    pub fn arrow_decimal_precision_scale(&self) -> Option<(u8, i8)> {
        let scale = self.decimals;
        if !matches!(self.type_code, 0 | 246) || scale == 31 || scale > 76 {
            return None;
        }
        let precision = self
            .column_length
            .checked_sub(u32::from(!self.is_unsigned()) + u32::from(scale != 0))?;
        (precision > 0 && precision <= 76 && u32::from(scale) <= precision)
            .then_some((precision as u8, scale as i8))
    }

    /// Declared fractional-second precision, independent of current value text.
    #[must_use]
    pub fn fractional_seconds_precision(&self) -> Option<u8> {
        (matches!(self.type_code, 7 | 11 | 12 | 17..=19) && self.decimals <= 6)
            .then_some(self.decimals)
    }

    pub(crate) fn parse(data: &[u8], base: usize) -> Result<Self, WireError> {
        let mut position = 0;
        let mut labels = [LabelSpan { start: 0, end: 0 }; 6];
        for label in &mut labels {
            let size = length(data, &mut position)?
                .ok_or(WireError::Malformed("NULL column metadata label"))?;
            let end = position
                .checked_add(size)
                .filter(|end| *end <= data.len())
                .ok_or(WireError::Malformed("truncated column metadata label"))?;
            *label = LabelSpan {
                start: base
                    .checked_add(position)
                    .ok_or(WireError::Malformed("column offset overflow"))?,
                end: base
                    .checked_add(end)
                    .ok_or(WireError::Malformed("column offset overflow"))?,
            };
            position = end;
        }
        let catalog = labels[0].start - base..labels[0].end - base;
        // character_set_results also converts metadata labels, including the
        // constant catalog. Every admitted legacy charset preserves ASCII;
        // server-only UTF-16/UCS-2/UTF-32 use these exact forms. This validates
        // the catalog without guessing the encoding of any other label.
        if !matches!(
            data.get(catalog),
            Some(b"def" | b"\0d\0e\0f" | b"d\0e\0f\0" | b"\0\0\0d\0\0\0e\0\0\0f")
        ) {
            return Err(WireError::Malformed("invalid column catalog"));
        }
        if length(data, &mut position)? != Some(12) || data.len().saturating_sub(position) != 12 {
            return Err(WireError::Malformed("invalid fixed column metadata length"));
        }
        let fixed = &data[position..];
        Ok(Self {
            labels,
            collation_id: u16::from_le_bytes([fixed[0], fixed[1]]),
            column_length: u32::from_le_bytes([fixed[2], fixed[3], fixed[4], fixed[5]]),
            type_code: fixed[6],
            flags: u16::from_le_bytes([fixed[7], fixed[8]]),
            decimals: fixed[9],
        })
    }
}

/// Immutable column metadata independent of all row bytes and Cursor state.
pub struct Columns {
    items: Buffer<Column>,
    bytes: Buffer<u8>,
    _owner: Reservation,
}
impl Columns {
    /// Keep necessary lazy native metadata work under its original quota.
    #[must_use]
    pub fn scope(&self) -> &Arc<Scope> {
        self._owner.scope()
    }
    /// Borrow one protocol label without allocating or decoding Python text.
    #[must_use]
    pub fn label(&self, index: usize, label: Label) -> Option<&[u8]> {
        let span = self.items.get(index)?.labels[label as usize];
        self.bytes.get(span.start..span.end)
    }
}
impl Deref for Columns {
    type Target = [Column];
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

/// Owned confirmation metadata, charged until it leaves result ownership.
/// Public packet parsing remains delegated to mysql_common.
pub struct Completion {
    packet: OkPacket<'static>,
    _owner: Reservation,
}
impl Completion {
    /// Keep the exact native packet and cover its owned diagnostic/state bytes.
    ///
    /// # Errors
    /// Returns the actual result or connection capacity failure.
    pub fn new(packet: OkPacket<'_>, scope: &Arc<Scope>) -> Result<Self, MemoryError> {
        let info = packet.info_ref().map_or(0, <[u8]>::len);
        let state = packet.session_state_info_ref().map_or(0, <[u8]>::len);
        // An overflowing request cannot fit alongside the live scope itself.
        // Let the scope report its configured limit, including for overflow.
        let owner = reserve_completion(scope, info, state)?;
        Ok(Self {
            packet: packet.into_owned(),
            _owner: owner,
        })
    }
}

fn reserve_completion(
    scope: &Arc<Scope>,
    info: usize,
    state: usize,
) -> Result<Reservation, MemoryError> {
    scope.charge(
        size_of::<Completion>()
            .saturating_add(info)
            .saturating_add(state),
    )
}

impl Deref for Completion {
    type Target = OkPacket<'static>;
    fn deref(&self) -> &Self::Target {
        &self.packet
    }
}

const CHUNK_BYTES: usize = 64 * 1024;
const CHUNK_CELLS: usize = 8192;
const OWNED_ROW: usize = CHUNK_BYTES / 2;

struct RowChunk {
    first: usize,
    bytes: Buffer<u8>,
    fields: Buffer<Cell>,
    dedicated: bool,
    uniform_prefix: bool,
    projected: bool,
}

impl RowChunk {
    fn new(scope: &Arc<Scope>, first: usize, dedicated: bool) -> Self {
        Self {
            first,
            bytes: Buffer::tracked(scope),
            fields: Buffer::tracked(scope),
            dedicated,
            projected: false,
            // With tight quotas, keep ordinary growth throughout. Shrinking
            // a still-useful prefix mid-page can force a second allocation
            // for the very next uniform row.
            uniform_prefix: first == 0 && !dedicated && scope.has_headroom(2 * CHUNK_BYTES),
        }
    }

    fn growth_target<T>(buffer: &Buffer<T>, additional: usize, limit: usize) -> usize {
        if buffer.capacity() - buffer.len() >= additional {
            return buffer.capacity();
        }
        // Bound speculative slack on irregular pages to 4 KiB per dimension.
        let increment = buffer.capacity().min(4096 / size_of::<T>());
        (buffer.capacity() + increment)
            .min(limit)
            .max(buffer.len() + additional)
    }

    // Speculative capacity must never prevent a smaller real row from fitting.
    fn grow<T>(buffer: &mut Buffer<T>, additional: usize, limit: usize) -> Result<(), MemoryError> {
        let target = Self::growth_target(buffer, additional, limit);
        if target == buffer.capacity() {
            return Ok(());
        }
        buffer
            .reserve_exact(target - buffer.len())
            .or_else(|_| buffer.reserve_exact(additional))
    }

    fn grow_row(
        &mut self,
        rows: usize,
        width: usize,
        columns: usize,
        scope: &Arc<Scope>,
    ) -> Result<(), MemoryError> {
        if self.uniform_prefix && self.bytes.len() != rows * width {
            self.uniform_prefix = false;
            // Only payload growth was projected on the first page. Keep
            // funded field slots available for the row that changed width.
            if self.projected {
                Self::tighten(&mut self.bytes, scope);
                self.projected = self.bytes.capacity() > self.bytes.len();
            }
        }
        if self.projected
            && (self.fields.capacity() - self.fields.len() < columns
                || self.bytes.capacity() - self.bytes.len() < width)
        {
            // A funded frame can still trigger growth in either dimension.
            // Keep enough credit to replace either buffer even as it fills.
            let bytes = Self::growth_target(&self.bytes, width, CHUNK_BYTES);
            let fields = Self::growth_target(&self.fields, columns, CHUNK_CELLS);
            let growth = (bytes - self.bytes.capacity())
                + (fields - self.fields.capacity()) * size_of::<Cell>();
            if !scope.has_headroom(growth + bytes.max(fields * size_of::<Cell>())) {
                self.reclaim(scope);
            }
        }
        Self::grow(&mut self.fields, columns, CHUNK_CELLS)?;
        let capacity = self.bytes.capacity();
        if capacity - self.bytes.len() >= width {
            return Ok(());
        }
        // Project only byte-dominated pages whose field slots fit within
        // the ordinary slack allowance. Leave room for a live replacement.
        if self.uniform_prefix
            && capacity > 4096
            && self.fields.len() * size_of::<Cell>() * (CHUNK_BYTES / 4096) <= self.bytes.len()
        {
            let target = (capacity * 2).min(CHUNK_BYTES);
            if scope
                .has_headroom(2 * target + width + size_of::<RowBatch>() + size_of::<Completion>())
            {
                if self.bytes.reserve_exact(target - self.bytes.len()).is_ok() {
                    self.projected = true;
                    return Ok(());
                }
                return self.bytes.reserve_exact(width);
            }
        }
        Self::grow(&mut self.bytes, width, CHUNK_BYTES)
    }

    fn tighten<T: Copy>(buffer: &mut Buffer<T>, scope: &Arc<Scope>) {
        if buffer.capacity() > buffer.len() {
            let mut exact = Buffer::tracked(scope);
            if exact.reserve_exact(buffer.len()).is_ok() && exact.extend_from_slice(buffer).is_ok()
            {
                *buffer = exact;
            }
        }
    }

    // Tightening is optional. Only the actual row reservation can reject a row.
    fn reclaim(&mut self, scope: &Arc<Scope>) {
        Self::tighten(&mut self.bytes, scope);
        let old_fields = self.fields.capacity();
        Self::tighten(&mut self.fields, scope);
        // The field replacement may have funded a previously blocked copy.
        if self.fields.capacity() < old_fields && self.bytes.capacity() > self.bytes.len() {
            Self::tighten(&mut self.bytes, scope);
        }
        self.projected &=
            self.bytes.capacity() > self.bytes.len() || self.fields.capacity() > self.fields.len();
    }
}

/// A row's locations and their matching payload owner.
#[derive(Clone, Copy)]
pub struct RowRef<'a> {
    /// Locations in column order.
    pub fields: &'a [Cell],
    /// Page bytes addressed by these locations.
    pub bytes: &'a [u8],
}

impl Deref for RowRef<'_> {
    type Target = [Cell];
    fn deref(&self) -> &Self::Target {
        self.fields
    }
}

impl<'a> RowRef<'a> {
    /// Look up one field, keeping a missing column distinct from protocol NULL.
    #[must_use]
    pub fn raw(self, index: usize) -> Option<Result<Option<&'a [u8]>, WireError>> {
        Some(self.fields.get(index)?.get(self.bytes))
    }
}

/// Consecutive rows from one immutable page, starting at a checked offset.
#[derive(Clone, Copy, Default)]
pub struct PageRows<'a> {
    fields: &'a [Cell],
    bytes: &'a [u8],
    width: usize,
}
impl<'a> Iterator for PageRows<'a> {
    type Item = RowRef<'a>;
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rows = self.len();
        (rows, Some(rows))
    }
    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.fields.is_empty() || self.width == 0 {
            return None;
        }
        let (fields, tail) = self.fields.split_at_checked(self.width)?;
        self.fields = tail;
        Some(RowRef {
            fields,
            bytes: self.bytes,
        })
    }
}

impl ExactSizeIterator for PageRows<'_> {
    fn len(&self) -> usize {
        self.fields.len().checked_div(self.width).unwrap_or(0)
    }
}

/// Complete native rows without an invented result terminator. A streaming
/// owner may retain this batch across local conversion failures and retry it
/// before reading any further network message.
pub struct RowBatch {
    /// Actual protocol representation, selected once for this result.
    pub encoding: super::value::RowEncoding,
    /// Immutable metadata with its own shared lifetime and capacity charge.
    pub columns: Arc<Columns>,
    /// Status from the actual legacy metadata EOF, when present. This is
    /// separate from the actual row terminator and never replaces its flags.
    pub metadata_status: Option<StatusFlags>,
    chunks: Buffer<RowChunk>,
    /// Actual complete row count.
    pub row_count: usize,
    _owner: Reservation,
}
impl RowBatch {
    /// Share only the allocation scope while preparing this result's native
    /// output strategies. It does not expose or lock the connection transport.
    #[must_use]
    pub fn scope(&self) -> &Arc<Scope> {
        self._owner.scope()
    }
    /// Capacity charge for one page descriptor, excluding the owned buffers.
    pub const PAGE_SLOT_BYTES: usize = size_of::<RowChunk>();

    /// Additional raw storage for a single incoming row, including its page
    /// slot, field index and, for copied rows, the second payload.
    #[must_use]
    pub fn staging_bytes(columns: usize, wire: usize) -> usize {
        Self::PAGE_SLOT_BYTES
            .saturating_add(columns.saturating_mul(size_of::<Cell>()))
            .saturating_add(if (OWNED_ROW..=MAX_FRAME_PAYLOAD).contains(&wire) {
                0
            } else {
                wire
            })
    }

    /// Consume complete leading rows and release fully consumed pages.
    pub fn skip_prefix(&mut self, count: usize) -> usize {
        let skipped = self.row_count.min(count);
        if skipped == 0 {
            return 0;
        }
        self.row_count -= skipped;
        if self.row_count == 0 {
            self.chunks = Buffer::tracked(self.scope());
            return skipped;
        }
        let head = self.chunks.partition_point(|chunk| chunk.first <= skipped) - 1;
        self.chunks.as_mut_slice().rotate_left(head);
        self.chunks.truncate(self.chunks.len() - head);
        let first = &mut self.chunks.as_mut_slice()[0];
        let removed = (skipped - first.first) * self.columns.len();
        first.fields.as_mut_slice().copy_within(removed.., 0);
        first.fields.truncate(first.fields.len() - removed);
        for chunk in self.chunks.as_mut_slice() {
            chunk.first = chunk.first.saturating_sub(skipped);
        }
        skipped
    }

    /// Whether the final row shares storage with previous rows on its page.
    #[must_use]
    pub fn tail_shares_page(&self) -> bool {
        self.chunks
            .last()
            .is_some_and(|page| page.fields.len() > self.columns.len())
    }

    /// Keep only the last row of a streaming batch. Shared pages require a
    /// compacted field index and payload. A standalone page moves intact.
    ///
    /// # Errors
    /// Returns a shape or slot allocation failure without changing this batch.
    pub fn retain_tail(
        &mut self,
        compact: Option<(Buffer<Cell>, Buffer<u8>)>,
    ) -> Result<(), ResultError> {
        if self.row_count == 1 && self.chunks.capacity() == 1 && compact.is_none() {
            return Ok(());
        }
        let mut chunks = Buffer::tracked(self.scope());
        chunks.reserve_exact(1)?;
        chunks.push(RowChunk::new(self.scope(), 0, true))?;
        let tail = &mut chunks.as_mut_slice()[0];
        if let Some((fields, bytes)) = compact {
            if fields.len() != self.columns.len() {
                return Err(WireError::Malformed("incomplete compacted row").into());
            }
            tail.fields = fields;
            tail.bytes = bytes;
        } else {
            let last = self
                .chunks
                .as_mut_slice()
                .last_mut()
                .filter(|page| page.fields.len() == self.columns.len())
                .ok_or(WireError::Malformed("missing standalone tail page"))?;
            std::mem::swap(tail, last);
            tail.first = 0;
        }
        self.chunks = chunks;
        self.row_count = 1;
        Ok(())
    }

    /// Check the complete shape required for a single CALL output snapshot.
    #[must_use]
    pub fn has_single_row(&self, width: usize) -> bool {
        self.row_count == 1 && self.row(0).is_some_and(|row| row.len() == width)
    }

    /// Borrow one row without allocation or connection locking.
    #[must_use]
    pub fn row(&self, index: usize) -> Option<RowRef<'_>> {
        self.row_with_hint(index, &mut 0)
    }

    /// Reuse a page index for sequential reads. Any stale hint is safe after
    /// a seek or a change of owner.
    #[must_use]
    pub fn row_with_hint(&self, index: usize, hint: &mut usize) -> Option<RowRef<'_>> {
        self.page_rows(index, hint)?.next()
    }

    /// Read consecutive rows from the requested position to the end of its page.
    #[must_use]
    pub fn page_rows(&self, index: usize, hint: &mut usize) -> Option<PageRows<'_>> {
        if index >= self.row_count {
            return None;
        }
        let contains = |slot: usize| {
            self.chunks.get(slot).is_some_and(|chunk| {
                index >= chunk.first
                    && self
                        .chunks
                        .get(slot + 1)
                        .is_none_or(|next| index < next.first)
            })
        };
        if !contains(*hint) {
            let next = hint.saturating_add(1);
            *hint = if contains(next) {
                next
            } else {
                self.chunks
                    .partition_point(|chunk| chunk.first <= index)
                    .checked_sub(1)?
            };
        }
        let chunk = self.chunks.get(*hint)?;
        let width = self.columns.len();
        let start = (index - chunk.first).checked_mul(width)?;
        Some(PageRows {
            width,
            fields: chunk.fields.get(start..)?,
            bytes: &chunk.bytes,
        })
    }
}

/// Native buffered rows and their actual received result terminator. The
/// dereference keeps existing borrowed row access on the same native owner.
pub struct Buffered {
    /// Complete row storage; metadata can outlive this storage separately.
    pub rows: RowBatch,
    /// Final received OK/EOF facts.
    pub completion: Completion,
}
impl Deref for Buffered {
    type Target = RowBatch;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}
impl DerefMut for Buffered {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rows
    }
}

/// Actual completed column definitions, before the first row is consumed.
pub struct Header {
    /// Actual row encoding of the current command.
    pub encoding: super::value::RowEncoding,
    /// The same immutable metadata used to scan subsequent rows.
    pub columns: Arc<Columns>,
    /// Status from a real legacy metadata EOF. Deprecated-EOF mode has no
    /// such packet and reports None; it never guesses output-parameter flags.
    pub metadata_status: Option<StatusFlags>,
}

/// A streaming boundary produced by the existing result parser.
pub enum StreamEvent {
    /// Column definitions ended; no first row has been read.
    Header(Header),
    /// One or more complete rows, without a completion claim.
    Rows(RowBatch),
    /// A real terminal OK/EOF for this set, including any short final batch.
    End {
        /// Complete remaining rows received before this actual terminator.
        tail: Option<RowBatch>,
        /// The actual validated server completion.
        completion: Completion,
        /// Some for a row set, None for a non-row command.
        total_rows: Option<usize>,
        /// Original per-set legacy metadata status, without guessed flags.
        metadata_status: Option<StatusFlags>,
    },
}

/// Work completed by one logical packet at a streaming row boundary.
pub struct StreamSkip {
    /// One for a validated row, zero for a terminator.
    pub rows: usize,
    /// Logical payload bytes processed, including a terminator's bytes.
    pub bytes: usize,
    /// The real End event, if the packet terminated this result set.
    pub end: Option<StreamEvent>,
}

/// A fully consumed response. A counted intermediate result deliberately
/// owns no complete row buffer or externally publishable metadata.
pub enum Response {
    /// A non-row statement's actual OK.
    Command(Completion),
    /// The final, buffered row result.
    Rows(Buffered),
    /// An intermediate row result consumed with bounded storage.
    Counted {
        /// Actual returned row count.
        rows: usize,
        /// Actual final response metadata.
        completion: Completion,
    },
}
impl Response {
    /// Borrow this set's existing allocation identity without retaining rows.
    #[must_use]
    pub fn scope(&self) -> &Arc<Scope> {
        match self {
            Self::Rows(rows) => rows.scope(),
            Self::Command(completion) | Self::Counted { completion, .. } => {
                completion._owner.scope()
            }
        }
    }
    /// Actual final OK/EOF metadata shared by counters and state updates.
    #[must_use]
    pub fn completion(&self) -> &OkPacket<'static> {
        match self {
            Self::Command(ok) => ok,
            Self::Rows(rows) => &rows.completion,
            Self::Counted { completion, .. } => completion,
        }
    }
}

/// Small actual facts from one fully received response. This survives a later
/// local publication failure without retaining its rows or metadata buffers.
#[derive(Clone, Copy)]
pub struct CommandConfirmation {
    pub(crate) count: u128,
    pub(crate) warnings: u16,
    pub(crate) last_insert_id: Option<u64>,
    status: StatusFlags,
    has_rows: bool,
}
impl CommandConfirmation {
    /// Actual rows or affected rows validated in this set's terminator.
    #[must_use]
    pub const fn count(self) -> u128 {
        self.count
    }

    /// Whether the actually parsed terminal response was a row result, even
    /// when its row count is zero. This is not inferred from SQL or counts.
    #[must_use]
    pub const fn has_rows(self) -> bool {
        self.has_rows
    }
    /// Status bits validated in the complete final terminator. They do not
    /// supply missing SESSION_TRACK values after local ownership failed.
    #[must_use]
    pub const fn status(self) -> StatusFlags {
        self.status
    }

    /// Capture only a complete native response, never a sent/partial command.
    #[must_use]
    pub fn from_response(response: &Response) -> Self {
        Self::from_completion(
            response.completion(),
            match response {
                Response::Command(_) => None,
                Response::Rows(result) => Some(result.row_count),
                Response::Counted { rows, .. } => Some(*rows),
            },
        )
    }

    /// Capture a real streaming set terminator, without inventing a buffered
    /// response or retaining any row data merely to describe its confirmation.
    #[must_use]
    pub fn from_completion(completion: &OkPacket<'_>, rows: Option<usize>) -> Self {
        Self {
            count: rows.map_or_else(
                || u128::from(completion.affected_rows()),
                |rows| rows as u128,
            ),
            warnings: completion.warnings(),
            last_insert_id: completion.last_insert_id(),
            status: completion.status_flags(),
            has_rows: rows.is_some(),
        }
    }
}

/// A complete ERR whose raw diagnostic allocation shares the result quota.
/// Parsing remains delegated to mysql_common; only ownership is adapted here.
pub struct ServerFailure {
    code: u16,
    state: Option<SqlState>,
    message: Buffer<u8>,
    _owner: Reservation,
}
impl ServerFailure {
    pub(crate) fn new(packet: &ServerError<'_>, scope: &Arc<Scope>) -> Result<Self, MemoryError> {
        // The incoming packet remains charged while this copy is allocated.
        // Buffer charges real capacity and any growth peak, not payload length.
        let owner = scope.charge(size_of::<Self>())?;
        let mut message = Buffer::tracked(scope);
        message.extend_from_slice(packet.message_ref())?;
        Ok(Self {
            code: packet.error_code(),
            state: packet.sql_state_ref().copied(),
            message,
            _owner: owner,
        })
    }
    /// Actual unsigned 16-bit server number, without client inference.
    #[must_use]
    pub fn error_code(&self) -> u16 {
        self.code
    }
    /// Actual optional protocol SQLSTATE.
    #[must_use]
    pub fn sql_state_ref(&self) -> Option<&SqlState> {
        self.state.as_ref()
    }
    /// Received bytes, including NUL or invalid diagnostic encoding.
    #[must_use]
    pub fn message_ref(&self) -> &[u8] {
        &self.message
    }
}
impl std::fmt::Debug for ServerFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerFailure")
            .field("code", &self.code)
            .field("state", &self.state)
            .field("message", &self.message)
            .finish()
    }
}
impl std::fmt::Display for ServerFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "server error {}: {}",
            self.code,
            String::from_utf8_lossy(&self.message)
        )
    }
}
impl std::error::Error for ServerFailure {}

/// Native collection errors with their actual origin preserved.
#[derive(Debug, thiserror::Error)]
pub enum ResultError {
    /// Malformed wire data or framing storage failure.
    #[error(transparent)]
    Wire(#[from] WireError),
    /// A complete server ERR packet.
    #[error("MySQL command failed: {0}")]
    Server(ServerFailure),
    /// A response outside the negotiated/public scope.
    #[error("unsupported MySQL response: {0}")]
    Unsupported(&'static str),
    /// Actual capacity, transient allocation or aggregate quota failure.
    #[error(transparent)]
    Memory(#[from] MemoryError),
}

#[derive(Clone, Copy)]
enum Phase {
    First,
    Columns(usize),
    MetadataEnd,
    Rows,
    Finished,
}

pub(crate) enum Delivery {
    Buffered(Response),
    Streaming(StreamEvent),
}

enum Payload<'a> {
    Borrowed(&'a [u8]),
    Owned(&'a mut Buffer<u8>),
}

impl Deref for Payload<'_> {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(data) => data,
            Self::Owned(data) => data,
        }
    }
}

/// Collector for one result under a shared allocation scope. Intermediate
/// results use the same parser while retaining only counts and completion.
pub struct Receiver {
    capabilities: CapabilityFlags,
    encoding: super::value::RowEncoding,
    phase: Phase,
    columns: Buffer<Column>,
    metadata: Buffer<u8>,
    chunks: Buffer<RowChunk>,
    column_count: usize,
    row_count: usize,
    confirmation: Option<CommandConfirmation>,
    server_err_received: bool,
    discard: bool,
    streaming: bool,
    set_option_ack: bool,
    frozen_columns: Option<Arc<Columns>>,
    batch_rows: usize,
    row_owner: Option<Reservation>,
    metadata_status: Option<StatusFlags>,
    scope: Arc<Scope>,
    _owner: Reservation,
}
impl Receiver {
    /// Start with owned capacity bookkeeping, without trusting remote counts.
    ///
    /// # Errors
    /// Returns a fixed native-owner quota failure.
    pub fn new(
        capabilities: CapabilityFlags,
        scope: Arc<Scope>,
        discard: bool,
    ) -> Result<Self, ResultError> {
        Self::with_encoding(
            capabilities,
            scope,
            discard,
            super::value::RowEncoding::Text,
        )
    }

    /// Receive metadata and rows using the actual request protocol. Binary
    /// rows share the same owners, quotas, terminators and error handling.
    ///
    /// # Errors
    /// Returns a fixed native-owner quota failure.
    pub fn with_encoding(
        capabilities: CapabilityFlags,
        scope: Arc<Scope>,
        discard: bool,
        encoding: super::value::RowEncoding,
    ) -> Result<Self, ResultError> {
        let owner = scope.charge(size_of::<Self>())?;
        Ok(Self {
            capabilities,
            encoding,
            phase: Phase::First,
            columns: Buffer::tracked(&scope),
            metadata: Buffer::tracked(&scope),
            chunks: Buffer::tracked(&scope),
            column_count: 0,
            row_count: 0,
            confirmation: None,
            server_err_received: false,
            discard,
            streaming: false,
            set_option_ack: false,
            frozen_columns: None,
            batch_rows: 0,
            row_owner: None,
            metadata_status: None,
            scope,
            _owner: owner,
        })
    }
    /// Convenience scope for independent native callers. Connection execution
    /// passes its shared pool to Query instead of creating an isolated pool.
    ///
    /// # Errors
    /// Returns actual fixed owner/metadata capacity failures.
    pub fn isolated(capabilities: CapabilityFlags, limit: usize) -> Result<Self, ResultError> {
        Self::new(
            capabilities,
            Scope::new(Pool::new(usize::MAX), limit)?,
            false,
        )
    }
    /// Consume a complete logical message under the original command deadline.
    ///
    /// # Errors
    /// Returns real server, unsupported, malformed or capacity failures. An
    /// incomplete or rejected result is never exposed as successful rows.
    pub fn push(&mut self, data: &[u8]) -> Result<Option<Response>, ResultError> {
        self.buffered(Payload::Borrowed(data))
    }

    pub(crate) fn push_owned(
        &mut self,
        data: &mut Buffer<u8>,
    ) -> Result<Option<Response>, ResultError> {
        self.buffered(Payload::Owned(data))
    }

    fn buffered(&mut self, payload: Payload<'_>) -> Result<Option<Response>, ResultError> {
        if self.streaming {
            return Err(WireError::Malformed("streaming receiver needs stream delivery").into());
        }
        self.consume(payload, usize::MAX, false)?
            .map(|event| match event {
                Delivery::Buffered(response) => Ok(response),
                Delivery::Streaming(_) => Err(WireError::Malformed("wrong result delivery").into()),
            })
            .transpose()
    }

    pub(crate) fn enable_streaming(&mut self) -> Result<(), ResultError> {
        if !matches!(self.phase, Phase::First) || self.discard {
            return Err(WireError::Malformed("invalid streaming receiver state").into());
        }
        self.streaming = true;
        Ok(())
    }

    /// Keep validating/counting this set without constructing further rows.
    /// Previously delivered batches remain owned by their external readers.
    pub(crate) fn discard_current_rows(&mut self) -> Result<(), ResultError> {
        if !self.streaming
            || !matches!(self.phase, Phase::Rows)
            || self.batch_rows != 0
            || !self.chunks.is_empty()
        {
            return Err(
                WireError::Malformed("discard requires a delivered current row boundary").into(),
            );
        }
        self.discard = true;
        self.release_empty_stream_storage();
        Ok(())
    }

    fn release_empty_stream_storage(&mut self) {
        self.row_owner = None;
        self.chunks = Buffer::tracked(&self.scope);
    }

    pub(crate) fn enable_set_option_ack(&mut self) {
        self.set_option_ack = true;
    }

    /// Reserve the exact storage of one completely owned row before parsing
    /// can change fields or counters. Failure preserves all initialized data.
    /// Only valid row packets may acquire the resumable capacity classification.
    pub(crate) fn preflight_stream_row(&mut self, data: &[u8]) -> Result<(), ResultError> {
        if !self.streaming
            || self.discard
            || !matches!(self.phase, Phase::Rows)
            || data.first() == Some(&0xff)
            || self.row_end(data)
        {
            return Ok(());
        }
        let result = (|| {
            if self.row_owner.is_none() {
                self.row_owner = Some(self.scope.charge(size_of::<RowBatch>())?);
            }
            self.prepare_row(
                data.len(),
                (OWNED_ROW..=MAX_FRAME_PAYLOAD).contains(&data.len()),
            )
        })();
        if let Err(error) = result {
            // This failure-only scan shares the wire decoders, not Python
            // values. A malformed row remains terminal even under pressure.
            self.scan_row(data, false)?;
            return Err(ResultError::Memory(error));
        }
        Ok(())
    }

    fn row_end(&self, data: &[u8]) -> bool {
        data.first() == Some(&0xfe)
            && if self
                .capabilities
                .contains(CapabilityFlags::CLIENT_DEPRECATE_EOF)
            {
                data.len() < MAX_FRAME_PAYLOAD
            } else {
                data.len() < 9
            }
    }

    #[cfg(test)]
    pub(crate) fn push_stream(
        &mut self,
        data: &[u8],
        rows: usize,
    ) -> Result<Option<StreamEvent>, ResultError> {
        if !self.streaming || rows == 0 {
            return Err(WireError::Malformed("invalid streaming delivery").into());
        }
        self.consume(Payload::Borrowed(data), rows, false)?
            .map(|event| match event {
                Delivery::Streaming(event) => Ok(event),
                Delivery::Buffered(_) => Err(WireError::Malformed("wrong result delivery").into()),
            })
            .transpose()
    }

    /// Validate and skip one complete message at a streaming row boundary.
    ///
    /// The caller keeps the incoming message charged to this result's scope
    /// through framing. Skipping creates no row batch and performs no batch
    /// preflight. Normal streaming delivery may resume on the following row.
    ///
    /// # Errors
    /// Rejects use before the header or while a batch is pending. Malformed
    /// packets, real server errors and completion quota failures are terminal.
    pub fn push_stream_skip(&mut self, data: &[u8]) -> Result<StreamSkip, ResultError> {
        if !self.streaming || !matches!(self.phase, Phase::Rows) || self.batch_rows != 0 {
            return Err(WireError::Malformed("skip requires a streaming row boundary").into());
        }
        if self.row_owner.is_some() {
            // A previous preflight can leave unused credit even though it
            // produced no rows. The caller still owns the pending message.
            self.release_empty_stream_storage();
        }
        let end = match self.consume(Payload::Borrowed(data), usize::MAX, true)? {
            None => None,
            Some(Delivery::Streaming(end @ StreamEvent::End { .. })) => Some(end),
            Some(_) => return Err(WireError::Malformed("wrong skip delivery").into()),
        };
        Ok(StreamSkip {
            rows: usize::from(end.is_none()),
            bytes: data.len(),
            end,
        })
    }

    pub(crate) fn push_stream_owned(
        &mut self,
        data: &mut Buffer<u8>,
        rows: usize,
    ) -> Result<Option<Delivery>, ResultError> {
        self.consume(Payload::Owned(data), rows, false)
    }

    fn consume(
        &mut self,
        data: Payload<'_>,
        rows: usize,
        skip: bool,
    ) -> Result<Option<Delivery>, ResultError> {
        if matches!(self.phase, Phase::Finished) {
            return Err(WireError::Malformed("result collector already consumed").into());
        }
        let result = self.push_inner(data, rows, skip);
        if result.is_err() {
            self.phase = Phase::Finished;
        }
        result
    }

    fn freeze_columns(&mut self) -> Result<Arc<Columns>, ResultError> {
        if let Some(columns) = &self.frozen_columns {
            return Ok(Arc::clone(columns));
        }
        let owner = self
            .scope
            .charge(size_of::<Columns>() + 2 * size_of::<usize>())?;
        let columns = Arc::new(Columns {
            items: std::mem::take(&mut self.columns),
            bytes: std::mem::take(&mut self.metadata),
            _owner: owner,
        });
        self.frozen_columns = Some(Arc::clone(&columns));
        Ok(columns)
    }

    fn take_rows(&mut self) -> Result<RowBatch, ResultError> {
        if self.discard {
            return Err(WireError::Malformed("discarded rows have no publishable storage").into());
        }
        let owner = if self.streaming {
            self.row_owner.take().ok_or(WireError::Malformed(
                "streaming row batch has no prepaid owner",
            ))?
        } else {
            self.scope.charge(size_of::<RowBatch>())?
        };
        let columns = self.freeze_columns()?;
        Ok(RowBatch {
            encoding: self.encoding,
            columns,
            metadata_status: self.metadata_status,
            chunks: std::mem::replace(&mut self.chunks, Buffer::tracked(&self.scope)),
            row_count: if self.streaming {
                std::mem::take(&mut self.batch_rows)
            } else {
                self.row_count
            },
            _owner: owner,
        })
    }

    pub(crate) fn take_stream_rows(&mut self) -> Result<Option<RowBatch>, ResultError> {
        if self.streaming && !self.discard && self.batch_rows != 0 {
            self.take_rows().map(Some)
        } else {
            Ok(None)
        }
    }

    fn header(&mut self, metadata_status: Option<StatusFlags>) -> Result<Delivery, ResultError> {
        Ok(Delivery::Streaming(StreamEvent::Header(Header {
            encoding: self.encoding,
            columns: self.freeze_columns()?,
            metadata_status,
        })))
    }

    pub(crate) fn legacy_out_has_tail(&self) -> bool {
        self.encoding == super::value::RowEncoding::Binary
            && self.metadata_status.is_some_and(|status| {
                status.contains(
                    StatusFlags::SERVER_PS_OUT_PARAMS | StatusFlags::SERVER_MORE_RESULTS_EXISTS,
                )
            })
    }
    /// Take facts recorded after a validated final OK/EOF but before fallible
    /// ownership. No row buffer or reference to the incoming packet is retained.
    pub fn take_confirmation(&mut self) -> Option<CommandConfirmation> {
        self.confirmation.take()
    }
    pub(crate) fn has_terminal_facts(&self) -> bool {
        self.confirmation.is_some() || self.server_err_received
    }
    pub(crate) fn invalidate_terminal_facts(&mut self) {
        self.confirmation = None;
        self.server_err_received = false;
    }
    /// A complete validated ERR remains a received response even if retaining
    /// its diagnostic bytes subsequently exceeds the local allocation quota.
    #[must_use]
    pub const fn received_server_err(&self) -> bool {
        self.server_err_received
    }
    fn finish(
        &mut self,
        packet: OkPacket<'_>,
        rows: Option<usize>,
    ) -> Result<Delivery, ResultError> {
        if !self.legacy_out_has_tail()
            && !packet
                .status_flags()
                .contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS)
        {
            self.confirmation = Some(CommandConfirmation::from_completion(&packet, rows));
        }
        let completion = Completion::new(packet, &self.scope)?;
        let delivery = if self.streaming {
            Delivery::Streaming(StreamEvent::End {
                tail: self.take_stream_rows()?,
                completion,
                total_rows: rows,
                metadata_status: self.metadata_status,
            })
        } else {
            Delivery::Buffered(match rows {
                None => Response::Command(completion),
                Some(rows) if self.discard => Response::Counted { rows, completion },
                Some(_) => Response::Rows(Buffered {
                    rows: self.take_rows()?,
                    completion,
                }),
            })
        };
        self.phase = Phase::Finished;
        Ok(delivery)
    }

    pub(crate) fn is_discarding(&self) -> bool {
        self.discard
    }

    pub(crate) fn retaining_rows(&self) -> bool {
        !self.discard && self.row_count != 0 && matches!(self.phase, Phase::Rows)
    }

    // A replacement must coexist with the original page. Keep its live
    // prefix affordable until we know whether the next frame fits the page.
    pub(crate) fn page_reclaim_reserve(&self) -> usize {
        match self.chunks.last() {
            Some(page) if !page.dedicated && page.projected => {
                let bytes = if page.bytes.capacity() > page.bytes.len() {
                    page.bytes.len()
                } else {
                    0
                };
                let fields = if page.fields.capacity() > page.fields.len() {
                    size_of_val(page.fields.as_slice())
                } else {
                    0
                };
                // Each replacement releases its old buffer before the next.
                bytes.max(fields)
            }
            _ => 0,
        }
    }

    pub(crate) fn reclaim_page_slack(&mut self) {
        if let Some(page) = self.chunks.as_mut_slice().last_mut()
            && !page.dedicated
        {
            page.reclaim(&self.scope);
        }
        // A held frame can also use spare column slots. Once rows start,
        // the buffered result's column count cannot grow further.
        RowChunk::tighten(&mut self.columns, &self.scope);
    }

    fn prepare_row(&mut self, width: usize, dedicated: bool) -> Result<(), MemoryError> {
        let columns = self.column_count;
        let first = if self.streaming {
            self.batch_rows
        } else {
            self.row_count
        };
        // Only preallocate a new page when the previous page's observed
        // average matches this row. The first page grows from its live prefix.
        let mut regular = false;
        if let Some(page) = self.chunks.as_mut_slice().last_mut()
            && !page.dedicated
        {
            if !dedicated
                && page.bytes.len() + width <= CHUNK_BYTES
                && page.fields.len() + columns <= CHUNK_CELLS
            {
                return page.grow_row(first - page.first, width, columns, &self.scope);
            }
            regular = !dedicated && page.bytes.len() == (first - page.first) * width;
            page.reclaim(&self.scope);
        }
        if self.chunks.len() == self.chunks.capacity() {
            if self.chunks.is_empty() {
                self.chunks.reserve_exact(1)?;
            } else {
                self.chunks
                    .reserve(1)
                    .or_else(|_| self.chunks.reserve_exact(1))?;
            }
        }
        let mut page = RowChunk::new(&self.scope, first, dedicated);
        let rows = if regular {
            (CHUNK_BYTES / width.max(1))
                .min(CHUNK_CELLS / columns)
                .max(1)
        } else {
            1
        };
        if rows > 1 {
            let projected = rows * (width + columns * size_of::<Cell>());
            // A prediction must leave room to replace its live prefix with
            // exact buffers before admitting a different, larger frame.
            if self.scope.has_headroom(
                2 * projected + width + size_of::<RowBatch>() + size_of::<Completion>(),
            ) {
                if page
                    .fields
                    .reserve_exact(rows * columns)
                    .and_then(|()| page.bytes.reserve_exact(rows * width))
                    .is_ok()
                {
                    page.projected = true;
                } else {
                    page = RowChunk::new(&self.scope, first, dedicated);
                }
            }
        }
        page.fields.reserve_exact(columns)?;
        if !dedicated {
            page.bytes.reserve_exact(width)?;
        }
        self.chunks.push(page)
    }

    fn scan_row(&mut self, data: &[u8], retain: bool) -> Result<(), ResultError> {
        let (base, fields) = if retain {
            let page = self
                .chunks
                .as_mut_slice()
                .last_mut()
                .ok_or(WireError::Malformed("missing result page"))?;
            (page.bytes.len(), Some(&mut page.fields))
        } else {
            (0, None)
        };
        match self.encoding {
            super::value::RowEncoding::Binary => crate::protocol::binary::scan_row(
                data,
                self.frozen_columns
                    .as_deref()
                    .map_or(self.columns.as_slice(), |columns| &columns[..]),
                base,
                fields,
            ),
            super::value::RowEncoding::Text => scan_text_row(data, self.column_count, base, fields),
        }
    }

    /// Accept only ordinary buffered rows that cannot change page storage.
    /// The caller still owns an equally funded frame for every fallback.
    pub(crate) fn try_cached_row(&mut self, data: &[u8]) -> Result<bool, ResultError> {
        if self.streaming || !self.retaining_rows() || matches!(data.first(), Some(0xff | 0xfe)) {
            return Ok(false);
        }
        let Some(page) = self.chunks.last() else {
            return Ok(false);
        };
        if page.dedicated
            || page.bytes.len() + data.len() > CHUNK_BYTES.min(page.bytes.capacity())
            || page.fields.len() + self.column_count > CHUNK_CELLS.min(page.fields.capacity())
            || (page.uniform_prefix
                && page.bytes.len() != (self.row_count - page.first) * data.len())
        {
            return Ok(false);
        }
        self.append_row(Payload::Borrowed(data), true)
            .inspect_err(|_| self.phase = Phase::Finished)?;
        Ok(true)
    }

    fn append_row(&mut self, payload: Payload<'_>, retain: bool) -> Result<(), ResultError> {
        let data = &payload[..];
        self.scan_row(data, retain)?;
        if retain {
            let page = self
                .chunks
                .as_mut_slice()
                .last_mut()
                .ok_or(WireError::Malformed("missing result page"))?;
            if page.dedicated
                && let Payload::Owned(bytes) = payload
            {
                page.bytes = std::mem::take(bytes);
            } else {
                page.bytes.extend_from_slice(data)?;
            }
        }
        self.row_count = self
            .row_count
            .checked_add(1)
            .ok_or(WireError::Malformed("row count overflow"))?;
        Ok(())
    }

    fn push_inner(
        &mut self,
        payload: Payload<'_>,
        rows: usize,
        skip: bool,
    ) -> Result<Option<Delivery>, ResultError> {
        let data = &payload[..];
        if data.first() == Some(&0xff) {
            let packet = packets::server_error(data, self.capabilities)?;
            self.server_err_received = true;
            return Err(ResultError::Server(ServerFailure::new(
                &packet,
                &self.scope,
            )?));
        }
        match self.phase {
            Phase::First => {
                let acknowledgement = if data.first() == Some(&0) {
                    Some(OkKind::Command)
                } else if self.set_option_ack && data.first() == Some(&0xfe) {
                    Some(if data.len() < 7 {
                        OkKind::LegacyEnd
                    } else {
                        OkKind::ResultEnd
                    })
                } else {
                    None
                };
                if let Some(kind) = acknowledgement {
                    let packet = packets::ok(data, self.capabilities, kind)?;
                    if self.set_option_ack
                        && packet
                            .status_flags()
                            .contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS)
                    {
                        return Err(WireError::Malformed(
                            "COM_SET_OPTION acknowledgement declares extra results",
                        )
                        .into());
                    }
                    return self.finish(packet, None).map(Some);
                }
                if self.set_option_ack {
                    return Err(WireError::Malformed(
                        "expected COM_SET_OPTION EOF/OK acknowledgement",
                    )
                    .into());
                }
                if data.first() == Some(&0xfb) {
                    return Err(ResultError::Unsupported("LOCAL INFILE is disabled"));
                }
                let mut position = 0;
                let count = length(data, &mut position)?
                    .ok_or(WireError::Malformed("NULL column count"))?;
                if position != data.len() || count == 0 {
                    return Err(WireError::Malformed("invalid result column count").into());
                }
                self.column_count = count;
                self.phase = Phase::Columns(count);
            }
            Phase::Columns(remaining) => {
                let base = if self.discard { 0 } else { self.metadata.len() };
                let column = Column::parse(data, base)?;
                if !self.discard {
                    self.metadata.extend_from_slice(data)?;
                }
                if !self.discard || self.encoding == super::value::RowEncoding::Binary {
                    self.columns.push(column)?;
                }
                self.phase = if remaining == 1 {
                    if self
                        .capabilities
                        .contains(CapabilityFlags::CLIENT_DEPRECATE_EOF)
                    {
                        Phase::Rows
                    } else {
                        Phase::MetadataEnd
                    }
                } else {
                    Phase::Columns(remaining - 1)
                };
                if self.streaming && matches!(self.phase, Phase::Rows) {
                    return self.header(None).map(Some);
                }
            }
            Phase::MetadataEnd => {
                let metadata = packets::ok(data, self.capabilities, OkKind::LegacyEnd)?;
                self.metadata_status = Some(metadata.status_flags());
                self.phase = Phase::Rows;
                if self.streaming {
                    return self.header(Some(metadata.status_flags())).map(Some);
                }
            }
            Phase::Rows => {
                // Canonical 0xFE field lengths need at least 2^24 data bytes.
                // Only a shorter negotiated end packet can terminate rows.
                let end = self.row_end(data);
                if end {
                    let kind = if self
                        .capabilities
                        .contains(CapabilityFlags::CLIENT_DEPRECATE_EOF)
                    {
                        OkKind::ResultEnd
                    } else {
                        OkKind::LegacyEnd
                    };
                    let packet = packets::ok(data, self.capabilities, kind)?;
                    return self.finish(packet, Some(self.row_count)).map(Some);
                }
                let retain = !self.discard && !skip;
                if retain && !self.streaming {
                    let transferable =
                        matches!(payload, Payload::Owned(_)) && data.len() <= MAX_FRAME_PAYLOAD;
                    let dedicated = transferable && data.len() >= OWNED_ROW;
                    if let Err(error) = self.prepare_row(data.len(), dedicated) {
                        if !transferable || dedicated {
                            return Err(error.into());
                        }
                        // The frame already owns its payload charge. A separate
                        // descriptor can fit even when copying the row cannot.
                        self.prepare_row(data.len(), true)?;
                    }
                }
                self.append_row(payload, retain)?;
                if self.streaming && retain {
                    self.batch_rows = self
                        .batch_rows
                        .checked_add(1)
                        .ok_or(WireError::Malformed("batch row count overflow"))?;
                    if self.batch_rows >= rows {
                        return self
                            .take_rows()
                            .map(|rows| Some(Delivery::Streaming(StreamEvent::Rows(rows))));
                    }
                }
            }
            Phase::Finished => {
                return Err(WireError::Malformed("result collector already consumed").into());
            }
        }
        Ok(None)
    }
}

fn scan_text_row(
    data: &[u8],
    columns: usize,
    base: usize,
    mut fields: Option<&mut Buffer<Cell>>,
) -> Result<(), ResultError> {
    if let Some(fields) = &mut fields {
        fields.reserve(columns)?;
    }
    // Every checked field lies inside this row. Preserve individual range
    // errors, including their order, for offsets at the NULL sentinel.
    let offsets_fit = base.saturating_add(data.len()) < u32::MAX as usize;
    let mut position = 0;
    for _ in 0..columns {
        let cell = match length(data, &mut position)? {
            None => Cell::null(),
            Some(size) => {
                let start = position;
                position = start
                    .checked_add(size)
                    .filter(|end| *end <= data.len())
                    .ok_or(WireError::Malformed("truncated text field"))?;
                if offsets_fit {
                    Cell {
                        start: (base + start) as u32,
                        end: (base + position) as u32,
                    }
                } else {
                    Cell::range(
                        base.checked_add(start)
                            .ok_or(WireError::Malformed("row offset overflow"))?,
                        base.checked_add(position)
                            .ok_or(WireError::Malformed("row offset overflow"))?,
                    )?
                }
            }
        };
        if let Some(fields) = &mut fields {
            fields.push(cell)?;
        }
    }
    if position != data.len() {
        return Err(WireError::Malformed("text row has trailing fields").into());
    }
    Ok(())
}

fn length(data: &[u8], position: &mut usize) -> Result<Option<usize>, WireError> {
    match lenenc::read(data, position) {
        Ok(value) => value
            .map(usize::try_from)
            .transpose()
            .map_err(|_| WireError::Malformed("field length does not fit native storage")),
        Err(lenenc::Error::Missing) => Err(WireError::Malformed("missing length-encoded field")),
        Err(lenenc::Error::Reserved) => Err(WireError::Malformed("invalid length-encoded marker")),
        Err(lenenc::Error::Truncated) => {
            Err(WireError::Malformed("truncated length-encoded integer"))
        }
    }
}

/// Whether the actual final status declares another result.
#[must_use]
pub fn has_more(response: &Response) -> bool {
    response
        .completion()
        .status_flags()
        .contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_expression_metadata_preserves_legacy_precision() {
        let mut c = Column {
            labels: [LabelSpan { start: 0, end: 0 }; 6],
            type_code: 246,
            collation_id: 63,
            column_length: 0,
            flags: 0,
            decimals: 0,
        };
        for p in [0, 38, 39, 65, 66, 76, 77] {
            c.column_length = p + 1;
            assert_eq!(c.precision(), (1..=65).contains(&p).then_some(p));
            assert_eq!(
                c.arrow_decimal_precision_scale(),
                (1..=76).contains(&p).then_some((p as u8, 0))
            );
        }
        c.type_code = 0;
        c.flags = ColumnFlags::UNSIGNED_FLAG.bits();
        c.decimals = 31;
        c.column_length = 39;
        assert_eq!(c.precision(), Some(38));
        assert_eq!(c.arrow_decimal_precision_scale(), None);
        c.decimals = 76;
        c.column_length = 77;
        assert_eq!(c.arrow_decimal_precision_scale(), Some((76, 76)));
        for length in [0, 76, u32::MAX] {
            c.column_length = length;
            assert_eq!(c.arrow_decimal_precision_scale(), None);
        }
        c.column_length = 77;
        c.type_code = 5;
        assert_eq!(c.arrow_decimal_precision_scale(), None);
    }

    #[test]
    fn validated_ack_facts_survive_completion_storage_failure_without_row_ownership() {
        use crate::session::query::ConfirmedPrefix;
        let pool = Pool::new(10_000);
        let probe = Scope::new(Arc::clone(&pool), 10_000).unwrap();
        let limit = probe.used() + size_of::<Receiver>();
        drop(probe);
        let scope = Scope::new(Arc::clone(&pool), limit).unwrap();
        let mut collector = Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41,
            Arc::clone(&scope),
            false,
        )
        .unwrap();
        // Valid complete OK: affected=5, insert ID=9, AUTOCOMMIT, warnings=3.
        // There is deliberately no remaining quota for an owned Completion.
        assert!(matches!(
            collector.push(&[0, 5, 9, 2, 0, 3, 0]),
            Err(ResultError::Memory(_))
        ));
        let confirmed = collector
            .take_confirmation()
            .expect("validated final ACK facts");
        assert_eq!(confirmed.status(), StatusFlags::SERVER_STATUS_AUTOCOMMIT);
        assert!(!confirmed.has_rows());
        assert!(collector.take_confirmation().is_none());
        drop(collector);
        drop(scope);
        assert_eq!(pool.used(), 0);
        let scope = Scope::new(Arc::clone(&pool), limit).unwrap();
        let mut control = Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41,
            Arc::clone(&scope),
            false,
        )
        .unwrap();
        control.enable_set_option_ack();
        assert!(matches!(
            control.push(&[0xfe, 3, 0, 3, 0]),
            Err(ResultError::Memory(_))
        ));
        let control_ack = control
            .take_confirmation()
            .expect("validated control EOF before local storage failure");
        assert_eq!(control_ack.count, 0);
        assert!(!control_ack.has_rows());
        assert_eq!(control_ack.warnings, 3);
        assert_eq!(
            control_ack.status(),
            StatusFlags::SERVER_STATUS_IN_TRANS | StatusFlags::SERVER_STATUS_AUTOCOMMIT
        );
        drop(control);
        drop(scope);
        assert_eq!(pool.used(), 0);
        let mut prefix = ConfirmedPrefix::default();
        prefix.record_confirmation(0..0, confirmed).unwrap();
        assert_eq!(
            (
                prefix.commands,
                prefix.source_rows,
                prefix.row_count,
                prefix.warnings,
                prefix.last_insert_id
            ),
            (1, 0, 5, 3, Some(9))
        );
        assert!(prefix.record_confirmation(1..2, confirmed).is_err());
        assert_eq!(prefix.commands, 1);

        let scope = Scope::new(Arc::clone(&pool), limit).unwrap();
        let mut malformed = Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41,
            Arc::clone(&scope),
            false,
        )
        .unwrap();
        assert!(malformed.push(&[0, 5]).is_err());
        assert!(malformed.take_confirmation().is_none());
        drop(malformed);
        let mut intermediate =
            Receiver::new(CapabilityFlags::CLIENT_PROTOCOL_41, scope, false).unwrap();
        assert!(intermediate.push(&[0, 5, 9, 10, 0, 3, 0]).is_err());
        assert!(intermediate.take_confirmation().is_none());
    }

    #[test]
    fn server_error_copy_charges_the_live_packet_peak_and_releases_ownership() {
        let caps = CapabilityFlags::CLIENT_PROTOCOL_41;
        let pool = Pool::new(100_000);
        let scope = Scope::new(Arc::clone(&pool), 10_000).unwrap();
        let mut input = Buffer::tracked(&scope);
        input.extend_from_slice(b"\xff\x26\x04#23000").unwrap();
        input.extend_from_slice(&[b'x'; 8000]).unwrap();
        let mut collector = Receiver::new(caps, Arc::clone(&scope), false).unwrap();
        assert!(matches!(
            collector.push(&input),
            Err(ResultError::Memory(MemoryError::Result { .. }))
        ));
        assert!(collector.received_server_err());
        assert!(collector.take_confirmation().is_none());
        drop(collector);
        drop(input);
        drop(scope);
        assert_eq!(pool.used(), 0);

        let scope = Scope::new(Arc::clone(&pool), 30_000).unwrap();
        let mut input = Buffer::tracked(&scope);
        input.extend_from_slice(b"\xff\x26\x04#23000a\0b").unwrap();
        let mut collector = Receiver::new(caps, Arc::clone(&scope), false).unwrap();
        let Err(ResultError::Server(error)) = collector.push(&input) else {
            panic!("expected a complete ERR")
        };
        assert_eq!(error.error_code(), 1062);
        assert_eq!(error.sql_state_ref().unwrap().as_bytes(), *b"23000");
        assert_eq!(error.message_ref(), b"a\0b");
        drop(input);
        drop(collector);
        drop(scope);
        assert_ne!(pool.used(), 0);
        drop(error);
        assert_eq!(pool.used(), 0);
    }
    #[test]
    fn competing_owners_and_pressure_transition() {
        for (limit, count) in [(32_768, 512), (1_048_576, 1025), (1_048_576, 2049)] {
            let pool = Pool::new(limit);
            let scope = Scope::new(Arc::clone(&pool), limit).unwrap();
            let other = Scope::new(Arc::clone(&pool), limit).unwrap();
            let mut receiver = Receiver::new(
                CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                Arc::clone(&scope),
                false,
            )
            .unwrap();
            receiver.push(&[1]).unwrap();
            receiver.push(&packet(253)).unwrap();
            for _ in 0..count {
                receiver.push(b"\x0a0123456789").unwrap();
            }

            let retained = match count {
                512 => 14_000,
                1025 => 31_000,
                _ => 52_000,
            };
            let pressure = other.charge(limit - retained);
            assert!(pressure.is_ok());
            assert!(receiver.push(b"\x0a0123456789").is_ok());
            drop(pressure);
            let Some(Response::Rows(rows)) = receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap()
            else {
                panic!()
            };
            let pressure = other.charge(limit - retained);
            assert!(pressure.is_ok());
            assert_eq!(
                rows.row(0).unwrap().raw(0).unwrap().unwrap(),
                Some(&b"0123456789"[..])
            );
            drop(pressure);
            drop(rows);
            drop(receiver);
            drop(other);
            drop(scope);
            assert_eq!(pool.used(), 0);
        }
    }
    #[test]
    fn page_growth_leaves_other_owners_their_exact_remaining_credit() {
        let limit = 1 << 20;
        let pool = Pool::new(limit);
        let mut rows = receiver(&pool, false);
        let left = Scope::new(Arc::clone(&pool), limit).unwrap();
        let right = Scope::new(Arc::clone(&pool), limit).unwrap();
        rows.push(&[1]).unwrap();
        rows.push(&packet(253)).unwrap();
        for n in 1..=2049 {
            rows.push(b"\x0a0123456789").unwrap();
            if matches!(n, 1025 | 2049) {
                let page = rows.chunks.last().unwrap();
                let expected = if n == 1025 {
                    (13824, 1536)
                } else {
                    (26112, 2560)
                };
                assert_eq!((page.bytes.capacity(), page.fields.capacity()), expected);
                let free = limit - pool.used();
                let first = left.charge(free / 2).unwrap();
                let second = right.charge(free - free / 2).unwrap();
                assert_eq!(pool.used(), limit);
                assert!(left.charge(1).is_err());
                drop(first);
                let third = left.charge(free / 2).unwrap();
                assert_eq!(pool.used(), limit);
                drop(second);
                drop(third);
            }
        }
        let Some(Response::Rows(batch)) = rows.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap() else {
            panic!("expected a completed row batch")
        };
        let held = right.charge(limit - pool.used()).unwrap();
        assert_eq!(
            batch.row(2048).unwrap().raw(0).unwrap().unwrap(),
            Some(&b"0123456789"[..])
        );
        drop(batch);
        drop(rows);
        drop(held);
        drop(left);
        drop(right);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn checked_row_offsets_preserve_sentinel_and_error_order() {
        let top = u32::MAX as usize;
        for base in [0, top - 3, top - 2] {
            let mut cells = Buffer::new();
            scan_text_row(b"\x01a", 1, base, Some(&mut cells)).unwrap();
            assert_eq!(
                (cells[0].start as usize, cells[0].end as usize),
                (base + 1, base + 2)
            );
        }
        let mut cells = Buffer::new();
        scan_text_row(b"\xfb", 1, top - 1, Some(&mut cells)).unwrap();
        assert_eq!(cells[0].get(&[]).unwrap(), None);
        assert!(matches!(
            scan_text_row(b"\x00", 1, top - 1, None),
            Err(ResultError::Wire(WireError::Malformed(
                "invalid owned field range"
            )))
        ));
        assert!(matches!(
            scan_text_row(b"\x03a", 1, usize::MAX, None),
            Err(ResultError::Wire(WireError::Malformed(
                "truncated text field"
            )))
        ));
        assert!(matches!(
            scan_text_row(b"\x01a", 1, usize::MAX, None),
            Err(ResultError::Wire(WireError::Malformed(
                "row offset overflow"
            )))
        ));
    }

    fn packet(type_code: u8) -> Vec<u8> {
        let mut data = Vec::new();
        for value in [
            b"def".as_slice(),
            b"db",
            b"alias",
            b"original",
            "名字".as_bytes(),
            b"name",
        ] {
            data.push(value.len() as u8);
            data.extend_from_slice(value);
        }
        data.extend_from_slice(&[12, 45, 0, 255, 0, 0, 0, type_code, 1, 0, 31, 0, 0]);
        data
    }
    fn receiver(pool: &Arc<Pool>, discard: bool) -> Receiver {
        Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            Scope::new(Arc::clone(pool), 1_000_000).unwrap(),
            discard,
        )
        .unwrap()
    }

    fn stream_receiver(
        scope: &Arc<Scope>,
        legacy: bool,
        encoding: super::super::value::RowEncoding,
    ) -> Receiver {
        let mut caps = CapabilityFlags::CLIENT_PROTOCOL_41;
        caps.set(CapabilityFlags::CLIENT_DEPRECATE_EOF, !legacy);
        let mut collector =
            Receiver::with_encoding(caps, Arc::clone(scope), false, encoding).unwrap();
        collector.enable_streaming().unwrap();
        assert!(collector.push_stream(&[1], 1).unwrap().is_none());
        let definition = collector.push_stream(&packet(253), 1).unwrap();
        let header = if legacy {
            assert!(definition.is_none());
            collector.push_stream(&[0xfe, 0, 0, 2, 0], 1).unwrap()
        } else {
            definition
        };
        let Some(StreamEvent::Header(header)) = header else {
            panic!("expected streaming header")
        };
        assert_eq!(
            header.columns.label(0, Label::OriginalName),
            Some(&b"name"[..])
        );
        assert_eq!(
            header.metadata_status,
            legacy.then_some(StatusFlags::SERVER_STATUS_AUTOCOMMIT)
        );
        collector
    }

    fn text_payload(width: usize) -> Vec<u8> {
        let mut data = match width {
            1 => return vec![0xfb],
            2..=251 => vec![(width - 1) as u8],
            254..=65538 => vec![0xfc, (width - 3) as u8, ((width - 3) >> 8) as u8],
            _ => {
                let mut header = vec![0xfd];
                header.extend_from_slice(&((width - 4) as u32).to_le_bytes()[..3]);
                header
            }
        };
        data.resize(width, b'x');
        data
    }

    #[test]
    fn paged_capacity_tracks_wire_and_cell_cost_at_tight_limits() {
        assert_eq!(size_of::<Cell>(), 8);
        for (count, widths) in [
            (1, [1 << 20; 2]),
            (2, [24579; 2]),
            (80, [24579; 2]),
            (32 * 8192, [1; 2]),
            (100_000, [11; 2]),
            (96, [28003, 11003]),
            (80, [32768, 24579]),
        ] {
            let useful = (0..count).map(|i| widths[i % 2] + 8).sum::<usize>();
            let limit = useful + useful / 10;
            let pool = Pool::new(limit);
            let scope = Scope::new(Arc::clone(&pool), limit).unwrap();
            let mut receiver = Receiver::new(
                CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                Arc::clone(&scope),
                false,
            )
            .unwrap();
            receiver.push(&[1]).unwrap();
            receiver.push(&packet(253)).unwrap();
            let data = widths.map(text_payload);
            for index in 0..count {
                let payload = &data[index % 2];
                let mut owned = Buffer::tracked(&scope);
                owned.reserve_exact(payload.len()).unwrap();
                owned.extend_from_slice(payload).unwrap();
                let pointer = owned.as_ptr();
                receiver.push_owned(&mut owned).unwrap();
                if payload.len() >= OWNED_ROW || (count == 2 && index == 1) {
                    assert_eq!(receiver.chunks.last().unwrap().bytes.as_ptr(), pointer);
                }
            }
            let Some(Response::Rows(mut rows)) = receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap()
            else {
                panic!("expected stored rows")
            };
            assert_eq!(rows.row_count, count);
            assert!(useful * 10 >= limit * 9);
            if widths == [24579; 2] && count > 2 {
                assert_eq!(rows.chunks[1].bytes.capacity(), 49158);
                assert_eq!(rows.chunks[1].fields.capacity(), 2);
            }
            if widths == [1; 2] {
                assert_eq!(rows.chunks[1].bytes.capacity(), 8192);
                assert_eq!(rows.chunks[1].fields.capacity(), 8192);
            }
            let mut hint = usize::MAX;
            for index in (0..count).rev().take(3).chain(0..count) {
                let row = rows.row_with_hint(index, &mut hint).unwrap();
                let value = row[0].get(row.bytes).unwrap();
                let width = widths[index % 2];
                assert_eq!(
                    value.map(<[u8]>::len),
                    match width {
                        1 => None,
                        2..=251 => Some(width - 1),
                        254..=65538 => Some(width - 3),
                        _ => Some(width - 4),
                    }
                );
            }
            let before = scope.used();
            rows.skip_prefix(count - 1);
            if count > 1 {
                assert!(scope.used() < before);
            }
            let tail = rows.row_with_hint(0, &mut hint).unwrap();
            assert_eq!(
                tail[0].get(tail.bytes).unwrap().is_none(),
                widths[(count - 1) % 2] == 1
            );
            drop(rows);
            drop(receiver);
            drop(scope);
            assert_eq!(pool.used(), 0);
        }
    }

    #[test]
    fn second_page_predictions_keep_wide_rows_affordable() {
        use super::super::value::RowEncoding;

        for encoding in [RowEncoding::Text, RowEncoding::Binary] {
            let payload = |width| match encoding {
                RowEncoding::Text => text_payload(width),
                RowEncoding::Binary if width == 1 => vec![0, 4],
                RowEncoding::Binary => [vec![0, 0], text_payload(width)].concat(),
            };
            // Each range starts above the live result cost and crosses the
            // threshold for projecting a full second page. Binary NULLs use
            // two wire bytes, so exercise their higher threshold separately.
            let null_limit = match encoding {
                RowEncoding::Text => 205_000,
                RowEncoding::Binary => 230_000,
            };
            for (count, width, wide, tail, minimum) in [
                (383, 259, 42_003, 30_003, 185_000),
                (12_692, 1, 46_003, 40_003, null_limit),
            ] {
                let prefix = payload(width);
                for limit in (minimum..=minimum + 35_000).step_by(1000) {
                    let pool = Pool::new(limit);
                    let scope = Scope::new(Arc::clone(&pool), limit).unwrap();
                    let mut receiver = Receiver::with_encoding(
                        CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                        Arc::clone(&scope),
                        false,
                        encoding,
                    )
                    .unwrap();
                    receiver.push(&[1]).unwrap();
                    receiver.push(&packet(253)).unwrap();
                    for _ in 0..count {
                        receiver.push(&prefix).unwrap();
                    }
                    for data in [payload(wide), payload(tail)] {
                        if !scope.has_headroom(data.len() + receiver.page_reclaim_reserve()) {
                            receiver.reclaim_page_slack();
                        }
                        let mut frame = Buffer::tracked(&scope);
                        frame.reserve_exact(data.len()).unwrap();
                        frame.extend_from_slice(&data).unwrap();
                        assert!(receiver.push_owned(&mut frame).unwrap().is_none());
                    }
                    let Some(Response::Rows(rows)) =
                        receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap()
                    else {
                        panic!("expected buffered rows");
                    };
                    assert_eq!(rows.row_count, count + 2);
                    for (index, length) in [(count - 1, width), (count, wide), (count + 1, tail)] {
                        let value = rows.row(index).unwrap().raw(0).unwrap().unwrap();
                        assert_eq!(value.map(<[u8]>::len), length.checked_sub(3));
                    }
                }
            }
        }
    }

    #[test]
    fn changed_prefix_reuses_funded_storage_under_pool_pressure() {
        for (owned, available) in [(false, 0), (true, 300), (true, 1000)] {
            let limit = 256 * 1024;
            let pool = Pool::new(limit);
            let other = Scope::new(Arc::clone(&pool), limit).unwrap();
            let mut result = receiver(&pool, false);
            result.push(&[1]).unwrap();
            result.push(&packet(253)).unwrap();
            let prefix = text_payload(259);
            for _ in 0..65 {
                result.push(&prefix).unwrap();
            }
            let row = text_payload(258);
            let held = other.charge(limit - pool.used() - available).unwrap();
            let before = pool.used();
            if owned {
                let mut frame = Buffer::tracked(&result.scope);
                frame.reserve_exact(row.len()).unwrap();
                frame.extend_from_slice(&row).unwrap();
                assert!(result.push_owned(&mut frame).unwrap().is_none());
            } else {
                assert!(result.push(&row).unwrap().is_none());
            }
            assert_eq!(pool.used(), before);
            assert_eq!(result.chunks.len(), 1);
            assert_eq!(result.page_reclaim_reserve(), 65 * prefix.len() + row.len());
            drop(held);
            let charged = pool.used();
            result.reclaim_page_slack();
            assert_eq!(result.page_reclaim_reserve(), 0);
            assert!(pool.used() < charged);
            let Some(Response::Rows(rows)) = result.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap() else {
                panic!("expected buffered rows");
            };
            assert_eq!(rows.row_count, 66);
            assert_eq!(
                rows.row(65).unwrap().raw(0).unwrap().unwrap(),
                Some(&row[3..])
            );
        }
    }

    #[test]
    fn temporary_input_charge_does_not_split_a_projected_page() {
        let limit = 208_000;
        let scope = Scope::new(Pool::new(limit), limit).unwrap();
        let mut result = Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            Arc::clone(&scope),
            false,
        )
        .unwrap();
        result.push(&[1]).unwrap();
        result.push(&packet(253)).unwrap();
        let prefix = text_payload(259);
        for _ in 0..468 {
            result.push(&prefix).unwrap();
        }
        for _ in 0..38 {
            result.push(&[0xfb]).unwrap();
        }
        let input = scope.charge(16 * 1024).unwrap();
        assert!(!scope.has_headroom(result.page_reclaim_reserve() + 1));
        result.reclaim_page_slack();
        let mut frame = Buffer::tracked(&scope);
        frame.reserve_exact(1).unwrap();
        frame.push(0xfb).unwrap();
        assert!(result.push_owned(&mut frame).unwrap().is_none());
        assert_eq!(result.chunks.len(), 2);
        assert_eq!(result.page_reclaim_reserve(), 215 * prefix.len() + 39);
        drop(frame);
        drop(input);
        result.reclaim_page_slack();
        assert_eq!(result.page_reclaim_reserve(), 0);
        let row = text_payload(101);
        for _ in 0..170 {
            result.push(&row).unwrap();
        }
        let mut tail = Buffer::tracked(&scope);
        tail.reserve_exact(58_003).unwrap();
        tail.extend_from_slice(&text_payload(58_003)).unwrap();
        assert!(result.push_owned(&mut tail).unwrap().is_none());
        let Some(Response::Rows(rows)) = result.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap() else {
            panic!("expected buffered rows");
        };
        assert_eq!(rows.row_count, 678);
        assert_eq!(rows.row(506).unwrap().raw(0).unwrap().unwrap(), None);
        assert_eq!(
            rows.row(507).unwrap().raw(0).unwrap().unwrap(),
            Some(&row[1..])
        );
        assert_eq!(
            rows.row(677)
                .unwrap()
                .raw(0)
                .unwrap()
                .unwrap()
                .unwrap()
                .len(),
            58_000
        );
    }

    #[test]
    fn partial_reclamation_uses_released_credit_and_keeps_unfunded_reserve() {
        for available in [2000, 33_000] {
            let limit = 256 * 1024;
            let pool = Pool::new(limit);
            let mut receiver = receiver(&pool, false);
            receiver.push(&[1]).unwrap();
            receiver.push(&packet(253)).unwrap();
            let row = text_payload(259);
            for _ in 0..383 {
                receiver.push(&row).unwrap();
            }
            // The second page holds 130 rows. Replacing its field slots
            // releases 984 bytes, enough to fund the payload only at 33,000 bytes.
            let live = 130 * row.len();
            assert_eq!(receiver.page_reclaim_reserve(), live);
            let held = receiver
                .scope
                .charge(limit - pool.used() - available)
                .unwrap();
            receiver.reclaim_page_slack();
            if available == 2000 {
                assert_eq!(receiver.page_reclaim_reserve(), live);
                drop(held);
                receiver.reclaim_page_slack();
            }
            assert_eq!(receiver.page_reclaim_reserve(), 0);
            assert_eq!(receiver.chunks.last().unwrap().bytes.capacity(), live);
        }
    }

    #[test]
    fn mixed_rows_preserve_replacement_credit_in_both_directions() {
        use super::super::value::RowEncoding;

        for encoding in [RowEncoding::Text, RowEncoding::Binary] {
            let (nulls, value, tail, value_minimum, null_minimum) = match encoding {
                RowEncoding::Text => (
                    text_payload(1),
                    text_payload(259),
                    text_payload(45_003),
                    190_000,
                    220_000,
                ),
                RowEncoding::Binary => (
                    vec![0, 4],
                    [vec![0, 0], text_payload(259)].concat(),
                    [vec![0, 0], text_payload(45_003)].concat(),
                    200_000,
                    245_000,
                ),
            };
            for (first, count, second, extra, minimum) in [
                (&value, 383, &nulls, 4000, value_minimum),
                (&value, 383, &nulls, 5000, value_minimum + 15_000),
                (&nulls, 12_692, &value, 200, null_minimum),
            ] {
                for limit in (minimum..=minimum + 40_000).step_by(1000) {
                    let scope = Scope::new(Pool::new(limit), limit).unwrap();
                    let mut receiver = Receiver::with_encoding(
                        CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                        Arc::clone(&scope),
                        false,
                        encoding,
                    )
                    .unwrap();
                    receiver.push(&[1]).unwrap();
                    receiver.push(&packet(253)).unwrap();
                    for (data, repeats) in [(first, count), (second, extra), (&tail, 1)] {
                        for _ in 0..repeats {
                            if !scope.has_headroom(data.len() + receiver.page_reclaim_reserve()) {
                                receiver.reclaim_page_slack();
                            }
                            let mut frame = Buffer::tracked(&scope);
                            frame.reserve_exact(data.len()).unwrap();
                            frame.extend_from_slice(data).unwrap();
                            assert!(receiver.push_owned(&mut frame).unwrap().is_none());
                        }
                    }
                    let Some(Response::Rows(rows)) =
                        receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap()
                    else {
                        panic!("expected buffered rows");
                    };
                    assert_eq!(rows.row_count, count + extra + 1);
                    for index in 0..rows.row_count {
                        let expected = if index == count + extra {
                            Some(45_000)
                        } else if (index < count) == (first == &value) {
                            Some(256)
                        } else {
                            None
                        };
                        let field = rows.row(index).unwrap().raw(0).unwrap().unwrap();
                        assert_eq!(field.map(<[u8]>::len), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn charged_wide_frames_survive_stream_batch_handoff() {
        use super::super::value::RowEncoding;
        for encoding in [RowEncoding::Text, RowEncoding::Binary] {
            for width in [1024, OWNED_ROW] {
                let pool = Pool::new(256 * 1024);
                let scope = Scope::new(Arc::clone(&pool), 256 * 1024).unwrap();
                let mut result = stream_receiver(&scope, false, encoding);
                for index in 0..=65 {
                    let mut frame = Buffer::tracked(&scope);
                    let payload = text_payload(if index == 65 { width } else { 259 });
                    if matches!(encoding, RowEncoding::Binary) {
                        frame.extend_from_slice(&[0, 0]).unwrap();
                    }
                    frame.extend_from_slice(&payload).unwrap();
                    result.preflight_stream_row(&frame).unwrap();
                    assert!(result.push_stream_owned(&mut frame, 100).unwrap().is_none());
                }
                let prefix = &result.chunks[0].bytes;
                assert!(prefix.capacity() - prefix.len() <= 4096);
                let mut end = Buffer::tracked(&scope);
                end.extend_from_slice(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap();
                let Some(Delivery::Streaming(StreamEvent::End {
                    tail: Some(batch), ..
                })) = result.push_stream_owned(&mut end, 100).unwrap()
                else {
                    panic!("expected the final batch");
                };
                drop(end);
                drop(result);
                drop(scope);
                assert_eq!(batch.row_count, 66);
                for (index, length) in [(0, 256), (64, 256), (65, width - 3)] {
                    let value = batch.row(index).unwrap().raw(0).unwrap().unwrap().unwrap();
                    assert_eq!(value.len(), length);
                    assert!(value.iter().all(|&b| b == b'x'));
                }
                drop(batch);
                assert_eq!(pool.used(), 0);
            }
        }
    }

    #[test]
    fn uniform_first_page_limits_payload_replacements() {
        let pool = Pool::new(1 << 20);
        let mut result = receiver(&pool, false);
        result.push(&[1]).unwrap();
        result.push(&packet(253)).unwrap();
        let row = text_payload(259);
        let mut requests = 0;
        let mut copied = 0;
        let mut capacity = 0;
        for index in 0..200 {
            result.push(&row).unwrap();
            let bytes = &result.chunks[0].bytes;
            if bytes.capacity() != capacity {
                requests += 1;
                copied += index * row.len();
                capacity = bytes.capacity();
            }
        }
        // Geometric growth up to the page limit copies less than two
        // payloads in total, including the final capped replacement.
        assert!(requests <= 9 && copied <= 255 * row.len());
        result.push(&text_payload(CHUNK_BYTES + 16)).unwrap();
        assert_eq!(result.chunks[0].bytes.capacity(), 200 * row.len());
        let Some(Response::Rows(batch)) = result.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap() else {
            panic!("expected stored rows");
        };
        drop(result);
        assert_eq!(batch.row_count, 201);
        for index in [0, 199, 200] {
            let value = batch.row(index).unwrap().raw(0).unwrap().unwrap().unwrap();
            let expected = if index == 200 { CHUNK_BYTES + 12 } else { 256 };
            assert_eq!(value.len(), expected);
            assert!(value.iter().all(|&byte| byte == b'x'));
        }
        drop(batch);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn changing_width_disables_projection_even_when_the_average_recovers() {
        let pool = Pool::new(1 << 20);
        let mut result = receiver(&pool, false);
        result.push(&[1]).unwrap();
        result.push(&packet(253)).unwrap();
        let prefix = text_payload(259);
        for _ in 0..65 {
            result.push(&prefix).unwrap();
        }
        for width in [258, 260, 259].into_iter().cycle().take(120) {
            result.push(&text_payload(width)).unwrap();
            let bytes = &result.chunks[0].bytes;
            assert!(bytes.capacity() - bytes.len() <= 4096);
        }
        drop(result);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn uniform_page_can_finish_with_only_the_exact_remaining_credit() {
        let limit = 1_000_000;
        let pool = Pool::new(limit);
        let mut result = receiver(&pool, false);
        result.push(&[1]).unwrap();
        result.push(&packet(253)).unwrap();
        let row = text_payload(259);
        for _ in 0..16 {
            result.push(&row).unwrap();
        }
        let remaining = 16 * (row.len() + size_of::<Cell>())
            + size_of::<Completion>()
            + size_of::<RowBatch>()
            + size_of::<Columns>()
            + 2 * size_of::<usize>();
        let held = result
            .scope
            .charge(limit - result.scope.used() - remaining)
            .unwrap();
        for _ in 0..16 {
            result.push(&row).unwrap();
        }
        let Some(Response::Rows(batch)) = result.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap() else {
            panic!("expected stored rows");
        };
        assert_eq!(batch.row_count, 32);
        assert_eq!(
            batch.row(31).unwrap().raw(0).unwrap().unwrap().unwrap(),
            &[b'x'; 256]
        );
        assert_eq!(result.scope.used(), limit);
        drop(held);
        drop(result);
        drop(batch);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn malformed_large_row_wins_over_stream_owner_pressure() {
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        let mut receiver = stream_receiver(&scope, false, super::super::value::RowEncoding::Text);
        let mut message = Buffer::tracked(&scope);
        message.extend_from_slice(&text_payload(OWNED_ROW)).unwrap();
        let pressure = scope.charge(65536 - scope.used()).unwrap();
        assert!(matches!(
            receiver.preflight_stream_row(&message),
            Err(ResultError::Memory(_))
        ));
        message.as_mut_slice()[1] += 1;
        assert!(matches!(
            receiver.preflight_stream_row(&message),
            Err(ResultError::Wire(WireError::Malformed(_)))
        ));
        assert_eq!(receiver.batch_rows, 0);
        drop(pressure);
    }

    #[test]
    fn streamed_skips_use_only_one_message_and_preserve_a_later_fetch() {
        use super::super::value::RowEncoding;
        let pool = Pool::new(8192);
        for (encoding, payload) in [
            (RowEncoding::Text, &b"\x03abc"[..]),
            (RowEncoding::Binary, &b"\x00\x00\x03abc"[..]),
        ] {
            for legacy in [false, true] {
                let scope = Scope::new(Arc::clone(&pool), 2048).unwrap();
                let mut collector = stream_receiver(&scope, legacy, encoding);
                let mut message = Buffer::tracked(&scope);
                message.extend_from_slice(payload).unwrap();
                let live = scope.used();
                let mut rows = 0;
                let mut bytes = 0;
                for _ in 0..100_000 {
                    let skipped = collector.push_stream_skip(&message).unwrap();
                    assert!(skipped.end.is_none());
                    rows += skipped.rows;
                    bytes += skipped.bytes;
                    assert_eq!(scope.used(), live);
                }
                assert_eq!(rows, 100_000);
                assert_eq!(bytes, rows * payload.len());
                assert_eq!(collector.chunks.capacity(), 0);

                collector.preflight_stream_row(&message).unwrap();
                let Some(StreamEvent::Rows(batch)) = collector.push_stream(&message, 1).unwrap()
                else {
                    panic!("expected a materialized row after skipping")
                };
                assert_eq!(batch.row_count, 1);
                assert_eq!(
                    batch.row(0).unwrap().raw(0).unwrap().unwrap(),
                    Some(&b"abc"[..])
                );

                let terminator: &[u8] = if legacy {
                    &[0xfe, 3, 0, 2, 0]
                } else {
                    &[0xfe, 0, 0, 2, 0, 3, 0]
                };
                message.clear();
                message.extend_from_slice(terminator).unwrap();
                let ended = collector.push_stream_skip(&message).unwrap();
                assert_eq!((ended.rows, ended.bytes), (0, terminator.len()));
                let Some(StreamEvent::End {
                    tail: None,
                    total_rows: Some(total),
                    completion,
                    metadata_status,
                }) = ended.end
                else {
                    panic!("expected a real terminator without buffered rows")
                };
                assert_eq!(total, rows + 1);
                assert_eq!(completion.warnings(), 3);
                assert_eq!(
                    completion.status_flags(),
                    StatusFlags::SERVER_STATUS_AUTOCOMMIT
                );
                assert_eq!(
                    metadata_status,
                    legacy.then_some(StatusFlags::SERVER_STATUS_AUTOCOMMIT)
                );
                assert_eq!(
                    collector.take_confirmation().unwrap().count(),
                    total as u128
                );
            }
        }
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn streamed_skip_retains_real_err_and_single_message_quota_failures() {
        use super::super::value::RowEncoding;
        use crate::protocol::framing::{MessageReader, Sequence};
        let pool = Pool::new(8192);
        let scope = Scope::new(pool, 2048).unwrap();
        let mut collector = stream_receiver(&scope, false, RowEncoding::Text);
        let mut input = Buffer::tracked(&scope);
        input.extend_from_slice(b"\x03abc").unwrap();
        collector.preflight_stream_row(&input).unwrap();
        assert!(collector.row_owner.is_some());
        assert_eq!(collector.push_stream_skip(&input).unwrap().rows, 1);
        assert!(collector.row_owner.is_none());

        let mut wire = vec![0, 16, 0, 0, 0xfc, 253, 15];
        wire.resize(4100, b'x');
        let mut reader = MessageReader::tracked(8192, &scope);
        assert!(matches!(
            reader.step(&mut wire.as_slice(), &mut Sequence::default()),
            Err(WireError::Memory(MemoryError::Result { required, limit: 2048 }))
                if required > 2048
        ));
        assert_eq!(collector.row_count, 1);
        drop(reader);

        input.clear();
        input.extend_from_slice(b"\xff\x26\x04#23000a\0b").unwrap();
        let Err(ResultError::Server(error)) = collector.push_stream_skip(&input) else {
            panic!("expected a real server ERR")
        };
        assert_eq!(error.error_code(), 1062);
        assert_eq!(error.sql_state_ref().unwrap().as_bytes(), *b"23000");
        assert_eq!(error.message_ref(), b"a\0b");
        assert!(collector.received_server_err());
        assert!(collector.take_confirmation().is_none());
        assert_eq!(collector.row_count, 1);
        assert!(collector.push_stream_skip(&input).is_err());
    }

    #[test]
    fn completion_quota_preserves_scope_limit_and_overflow_classification() {
        let pool = Pool::new(65_536);
        let scope = Scope::new(pool, 1024).unwrap();
        let baseline = scope.used();
        assert!(matches!(
            reserve_completion(&scope, usize::MAX, 1),
            Err(MemoryError::Result {
                required: usize::MAX,
                limit: 1024
            })
        ));
        let mut packet = vec![0, 0, 0, 2, 0, 0, 0, 0xfc, 0, 4];
        packet.resize(packet.len() + 1024, b'x');
        let packet = packets::ok(
            &packet,
            CapabilityFlags::CLIENT_PROTOCOL_41,
            OkKind::Command,
        )
        .unwrap();
        assert!(matches!(
            Completion::new(packet, &scope),
            Err(MemoryError::Result { required, limit: 1024 })
                if required == baseline + size_of::<Completion>() + 1024
        ));
        assert_eq!(scope.used(), baseline);
        let mut untracked = Buffer::<u8>::new();
        assert!(matches!(
            untracked.reserve(usize::MAX),
            Err(MemoryError::Allocation(_))
        ));
    }

    #[test]
    fn zero_row_completion_is_not_a_no_row_command_confirmation() {
        let pool = Pool::new(1_000_000);
        let mut rows = receiver(&pool, false);
        rows.push(&[1]).unwrap();
        rows.push(&packet(253)).unwrap();
        let row_response = rows.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap().unwrap();
        assert!(matches!(&row_response, Response::Rows(value) if value.row_count == 0));
        assert!(rows.take_confirmation().unwrap().has_rows());
        assert!(CommandConfirmation::from_response(&row_response).has_rows());
        let mut command = receiver(&pool, false);
        let command_response = command.push(&[0, 0, 0, 2, 0, 0, 0]).unwrap().unwrap();
        assert!(matches!(&command_response, Response::Command(_)));
        assert!(!command.take_confirmation().unwrap().has_rows());
        assert!(!CommandConfirmation::from_response(&command_response).has_rows());
        drop(row_response);
        drop(command_response);
        drop(rows);
        drop(command);
        assert_eq!(pool.used(), 0);
    }
    #[test]
    fn skip_prefix_preserves_values_and_releases_consumed_storage() {
        for width in [1, 2] {
            for count in [0, 1, 2, usize::MAX] {
                let pool = Pool::new(1_000_000);
                let mut collector = receiver(&pool, false);
                collector.push(&[width]).unwrap();
                for _ in 0..width {
                    collector.push(&packet(253)).unwrap();
                }
                let length = 2 * usize::from(width);
                collector.push(&b"\x01a\x01b"[..length]).unwrap();
                collector.push(&b"\x01c\x01d"[..length]).unwrap();
                let Response::Rows(mut batch) =
                    collector.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap().unwrap()
                else {
                    panic!("expected two rows");
                };
                let before = pool.used();
                let expected = count.min(2);
                assert_eq!(batch.skip_prefix(count), expected);
                assert_eq!(batch.row_count, 2 - expected);
                assert!(pool.used() <= before);
                for index in 0..batch.row_count {
                    let row = batch.row(index).unwrap();
                    for (column, cell) in row.iter().enumerate() {
                        let offset = (expected + index) * 2 + column;
                        assert_eq!(
                            cell.get(row.bytes).unwrap(),
                            Some(&b"abcd"[offset..=offset])
                        );
                    }
                }
                assert_eq!(batch.skip_prefix(usize::MAX), 2 - expected);
                assert_eq!(batch.skip_prefix(1), 0);
                assert!(batch.chunks.is_empty());
                assert!(pool.used() < before);
                assert!(batch.row(0).is_none());
            }
        }
    }

    #[test]
    fn metadata_matches_public_packet_parser_and_has_separate_ownership() {
        let data = packet(253);
        let native = Column::parse(&data, 0).unwrap();
        let mut input = mysql_common::io::ParseBuf(&data);
        let reference: mysql_common::packets::Column = input.parse(()).unwrap();
        assert_eq!(native.type_code, reference.column_type() as u8);
        assert_eq!(native.collation_id, reference.character_set());
        assert_eq!(native.column_length, reference.column_length());
        assert_eq!(native.flags, reference.flags().bits());
        let pool = Pool::new(1_000_000);
        let mut collector = receiver(&pool, false);
        collector.push(&[1]).unwrap();
        collector.push(&data).unwrap();
        collector.push(b"\x03abc").unwrap();
        let Response::Rows(rows) = collector.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap().unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(
            rows.row(0).unwrap().raw(0).unwrap().unwrap(),
            Some(b"abc".as_slice())
        );
        let columns = Arc::clone(&rows.columns);
        assert_eq!(columns.label(0, Label::Name), Some("名字".as_bytes()));
        drop(collector);
        let before = pool.used();
        assert_eq!(rows.row_count, 1);
        let storage =
            rows.chunks[0].bytes.capacity() + rows.chunks[0].fields.capacity() * size_of::<Cell>();
        assert!(storage > 0);
        drop(rows.rows);
        assert!(before - pool.used() >= storage);
        let after_rows = pool.used();
        drop(rows.completion);
        assert!(pool.used() < after_rows);
        assert_eq!(columns.label(0, Label::Table), Some(b"alias".as_slice()));
        assert_ne!(pool.used(), 0);
        drop(columns);
        assert_eq!(pool.used(), 0);
    }
    #[test]
    fn intermediate_rows_are_validated_and_counted_without_full_storage() {
        let pool = Pool::new(1_000_000);
        let mut collector = receiver(&pool, true);
        collector.push(&[1]).unwrap();
        collector.push(&packet(253)).unwrap();
        let baseline = pool.used();
        for _ in 0..10_000 {
            collector.push(b"\x03abc").unwrap();
        }
        assert_eq!(pool.used(), baseline);
        let Response::Counted { rows, .. } =
            collector.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap().unwrap()
        else {
            panic!("expected counted rows")
        };
        assert_eq!(rows, 10_000);
        drop(collector);
        assert_eq!(pool.used(), 0);
    }
    #[test]
    fn unknown_type_metadata_is_preserved_but_bad_row_shape_is_terminal() {
        let pool = Pool::new(1_000_000);
        let mut collector = receiver(&pool, false);
        collector.push(&[1]).unwrap();
        collector.push(&packet(0xaa)).unwrap();
        collector.push(&[0xfb]).unwrap();
        let Response::Rows(rows) = collector.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap().unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(rows.columns[0].type_code, 0xaa);
        assert_eq!(rows.row(0).unwrap().raw(0).unwrap().unwrap(), None);
        let mut invalid = receiver(&pool, true);
        invalid.push(&[1]).unwrap();
        invalid.push(&packet(253)).unwrap();
        assert!(invalid.push(b"\x05abc").is_err());
        assert!(invalid.push(b"\x03abc").is_err());
    }
}
