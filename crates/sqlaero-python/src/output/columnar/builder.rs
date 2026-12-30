//! Size each batch before allocating its final typed buffers.
#![deny(unsafe_code)]
use super::{
    CHUNK_BYTES, Code, ColumnarPlan, LiveCharges,
    accounting::{ChargeToken, claim_buffer},
    estimate_polars_bridge_bytes, invalid, overflow, reserve,
    schema::ColumnarKind,
};
use crate::{
    control::{self, Checkpoint},
    errors, output,
    providers::ColumnarProvider,
};
use arrow_array::{RecordBatch, make_array};
use arrow_buffer::{ArrowNativeType, Buffer as ArrowBuffer, i256};
use arrow_data::ArrayData;
use arrow_schema::DataType as D;
use pyo3::prelude::*;
use sqlaero_core::{
    charset::{codec::CodecError, output::OutputCodec},
    memory::{Buffer, Reservation, Scope},
    protocol::binary,
    result::{
        decode::{self, ContentError, Integer, Kind},
        text::{RowBatch, RowRef},
        value::{FieldValue as V, RowEncoding},
        vector,
    },
};
use sqlaero_transcode::temporal::{days_since_unix_epoch, unix_microseconds};
use std::{cell::Cell, ops::Range, sync::Arc};

/// Contiguous part of a retained batch. first_row is the absolute index
/// corresponding to range.start, including rows consumed by earlier SS reads.
pub(crate) struct RowSlice<'a> {
    pub(crate) batch: &'a RowBatch,
    pub(crate) range: Range<usize>,
    pub(crate) first_row: usize,
}
#[derive(Clone, Copy)]
struct Row<'a> {
    batch: &'a RowBatch,
    view: RowRef<'a>,
    absolute: usize,
}
impl Row<'_> {
    fn raw(&self, py: Python<'_>, index: usize) -> PyResult<Option<&[u8]>> {
        self.view
            .raw(index)
            .ok_or_else(|| invalid(py, "missing row field"))?
            .map_err(|e| errors::wire(py, e))
    }
    fn value(&self, py: Python<'_>, index: usize) -> PyResult<V<'_>> {
        let Some(raw) = self.raw(py, index)? else {
            return Ok(V::Null);
        };
        if self.batch.encoding == RowEncoding::Binary {
            let col = self
                .batch
                .columns
                .get(index)
                .ok_or_else(|| invalid(py, "missing column"))?;
            binary::value(col, raw).map_err(|e| errors::wire(py, e))
        } else {
            Ok(V::Bytes(raw))
        }
    }
}

fn note(py: Python<'_>, absolute: usize, index: usize, e: &PyErr) {
    errors::note_format(
        py,
        e,
        format_args!("while decoding result row {absolute}, column {index}"),
    );
}

/// A batch start costs only a borrowed slice and an offset. A row that
/// exceeds a column limit remains at the front for the next measurement.
#[derive(Clone, Copy)]
struct Rows<'a> {
    slices: &'a [RowSlice<'a>],
    offset: usize,
}

impl<'a> Rows<'a> {
    fn scan(
        &mut self,
        py: Python<'_>,
        mut remaining: usize,
        mut accept: impl FnMut(Row<'a>) -> PyResult<bool>,
    ) -> PyResult<()> {
        let mut hint = 0;
        while let Some((slice, rest)) = self.slices.split_first() {
            if remaining == 0 {
                break;
            }
            if self.offset == slice.range.len() {
                self.slices = rest;
                self.offset = 0;
                hint = 0;
                continue;
            }
            let local = slice.range.start + self.offset;
            let absolute = slice.first_row + self.offset;
            let page = slice
                .batch
                .page_rows(local, &mut hint)
                .filter(|page| page.len() != 0)
                .ok_or_else(|| {
                    let error = invalid(py, "missing row field");
                    note(py, absolute, 0, &error);
                    error
                })?;
            let count = page.len().min(slice.range.end - local).min(remaining);
            for (i, view) in page.take(count).enumerate() {
                if !accept(Row {
                    batch: slice.batch,
                    view,
                    absolute: absolute + i,
                })? {
                    self.offset += i;
                    return Ok(());
                }
            }
            self.offset += count;
            remaining -= count;
        }
        Ok(())
    }
}
pub(super) struct Built {
    pub(super) batches: Vec<RecordBatch>,
    pub(super) charges: Vec<Arc<ChargeToken>>,
    pub(super) descriptors: Vec<Reservation>,
    pub(super) copies: Vec<Arc<ChargeToken>>,
    pub(super) row_count: usize,
}
#[derive(Default, Clone, Copy)]
struct Size {
    bytes: usize,
    children: usize,
    nulls: bool,
}

struct Context<'a> {
    py: Python<'a>,
    scope: &'a Arc<Scope>,
    live: Option<&'a LiveCharges>,
    control: Option<&'a dyn Checkpoint>,
    cells: Cell<usize>,
    bytes: Cell<usize>,
}
impl Context<'_> {
    // Fragments are at most 32 KiB plus a partial code point. Check early
    // so two adjacent fragments never hide more than 64 KiB of work.
    fn work(&self, bytes: usize) -> PyResult<()> {
        let used = self.bytes.get().saturating_add(bytes);
        let cells = self.cells.get() + usize::from(bytes == 0);
        if used >= CHUNK_BYTES - 4 || cells >= 64 {
            self.bytes.set(0);
            self.cells.set(0);
            control::checkpoint(self.py, self.control)
        } else {
            self.cells.set(cells);
            self.bytes.set(used);
            Ok(())
        }
    }
    fn buffer<T>(&self, n: usize) -> PyResult<Buffer<T>> {
        let mut b = Buffer::tracked(self.scope);
        b.reserve_exact(n).map_err(|e| output::memory(self.py, e))?;
        Ok(b)
    }
    fn charge(&self, n: usize) -> PyResult<Reservation> {
        self.scope.charge(n).map_err(|e| output::memory(self.py, e))
    }
    fn text(
        &self,
        raw: &[u8],
        codec: OutputCodec,
        set: bool,
        mut emit: impl FnMut(Option<&[u8]>) -> PyResult<()>,
    ) -> PyResult<Size> {
        // Keep validation plus a possible diagnostic rescan within one chunk.
        if !set
            && matches!(codec, OutputCodec::Utf8(_))
            && !raw.is_empty()
            && raw.len() <= CHUNK_BYTES / 2
            && std::str::from_utf8(raw).is_ok()
        {
            emit(Some(raw))?;
            self.work(raw.len())?;
            return Ok(Size {
                bytes: raw.len(),
                children: 0,
                nulls: false,
            });
        }
        let mut size = Size::default();
        let mut pos = 0;
        let mut progress = 0;
        while pos < raw.len() {
            let (ch, end) = match codec.point(raw, pos) {
                Ok(pair) => pair,
                Err(CodecError::Decode { start, end }) => {
                    return Err(output::unicode_decode_error(
                        self.py,
                        raw,
                        codec,
                        start,
                        end,
                        b"invalid or incomplete byte sequence",
                        self.control,
                    ));
                }
                Err(CodecError::Wire(e)) => return Err(errors::wire(self.py, e)),
                Err(_) => {
                    return Err(errors::client(
                        self.py,
                        Code::UnsupportedCharset,
                        "output charset conversion is unavailable",
                    ));
                }
            };
            if set && ch == ',' {
                size.children += 1;
                emit(None)?;
            } else {
                let mut utf8 = [0; 4];
                let bytes = ch.encode_utf8(&mut utf8).as_bytes();
                size.bytes = size
                    .bytes
                    .checked_add(bytes.len())
                    .ok_or_else(|| overflow(self.py))?;
                emit(Some(bytes))?;
            }
            pos = end;
            if pos - progress >= CHUNK_BYTES {
                self.work(pos - progress)?;
                progress = pos;
            }
        }
        self.work(pos - progress)?;
        if set && !raw.is_empty() {
            size.children += 1;
            emit(None)?;
        }
        Ok(size)
    }
    fn measure(&self, kind: &ColumnarKind, raw: Option<&[u8]>, limit: usize) -> PyResult<Size> {
        self.work(0)?;
        let Some(raw) = raw else {
            return Ok(Size {
                nulls: true,
                ..Size::default()
            });
        };
        if raw.len() > i32::MAX as usize {
            return Err(invalid(self.py, "field exceeds Arrow offset limit"));
        }
        let mut size = Size::default();
        match kind.decode.kind {
            Kind::Text | Kind::Set => {
                size = self.text(
                    raw,
                    kind.decode.text,
                    matches!(kind.decode.kind, Kind::Set),
                    |_| Ok(()),
                )?
            }
            Kind::Geometry => size.bytes = raw.len().saturating_sub(4),
            Kind::Vector => {
                for chunk in raw.chunks(CHUNK_BYTES) {
                    size.children += vector::validate(chunk).map_err(|e| invalid(self.py, e.0))?;
                    self.work(chunk.len())?;
                }
                size.bytes = raw.len();
            }
            Kind::Bytes | Kind::Bit { integer: false, .. } => size.bytes = raw.len(),
            _ => self.work(raw.len())?,
        }
        if size.bytes > limit || size.children > limit {
            return Err(invalid(
                self.py,
                "field exceeds Arrow variable buffer limit",
            ));
        }
        Ok(size)
    }
}
#[cfg(test)]
pub(super) fn build(
    py: Python<'_>,
    plan: &ColumnarPlan,
    slices: &[RowSlice<'_>],
    scope: &Arc<Scope>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Built> {
    build_tracked(py, plan, slices, scope, control, None)
}

pub(super) fn build_tracked(
    py: Python<'_>,
    plan: &ColumnarPlan,
    slices: &[RowSlice<'_>],
    scope: &Arc<Scope>,
    control: Option<&dyn Checkpoint>,
    live: Option<&LiveCharges>,
) -> PyResult<Built> {
    build_inner(py, plan, slices, scope, control, live, i32::MAX as usize)
}

#[cfg(test)]
pub(super) fn build_limited(
    py: Python<'_>,
    plan: &ColumnarPlan,
    slices: &[RowSlice<'_>],
    scope: &Arc<Scope>,
    control: Option<&dyn Checkpoint>,
    limit: usize,
) -> PyResult<Built> {
    build_inner(
        py,
        plan,
        slices,
        scope,
        control,
        None,
        limit.min(i32::MAX as usize),
    )
}

fn build_inner(
    py: Python<'_>,
    plan: &ColumnarPlan,
    slices: &[RowSlice<'_>],
    scope: &Arc<Scope>,
    control: Option<&dyn Checkpoint>,
    live: Option<&LiveCharges>,
    limit: usize,
) -> PyResult<Built> {
    control::checkpoint(py, control)?;
    let cx = Context {
        py,
        scope,
        control,
        live,
        cells: Cell::new(0),
        bytes: Cell::new(0),
    };
    for slice in slices {
        if slice.range.start > slice.range.end
            || slice.range.end > slice.batch.row_count
            || slice.batch.columns.len() != plan.kinds.len()
            || slice.first_row.checked_add(slice.range.len()).is_none()
        {
            return Err(invalid(py, "invalid columnar row slice"));
        }
    }
    let mut rows = Rows { slices, offset: 0 };
    let mut built = Built {
        batches: Vec::new(),
        charges: Vec::new(),
        descriptors: reserve(py, 1)?,
        copies: Vec::new(),
        row_count: 0,
    };
    // Cover the stream and schema even when the reader yields no batches.
    let descriptors = plan.bridge_descriptor_bytes().ok_or_else(|| overflow(py))?;
    built.descriptors.push(cx.charge(descriptors)?);
    let mut sizes = reserve(py, plan.kinds.len())?;
    let mut next = reserve(py, plan.kinds.len())?;
    while !rows.slices.is_empty() {
        let start = rows;
        sizes.clear();
        sizes.resize(plan.kinds.len(), Size::default());
        // Only commit the new size vector if every column fits this row.
        let mut count = 0usize;
        rows.scan(py, usize::MAX, |row| {
            next.clear();
            for (i, (kind, total)) in plan.kinds.iter().zip(&sizes).enumerate() {
                let cell = row
                    .raw(py, i)
                    .and_then(|raw| cx.measure(kind, raw, limit))
                    .inspect_err(|e| note(py, row.absolute, i, e))?;
                if cell.bytes > limit - total.bytes || cell.children > limit - total.children {
                    return Ok(false);
                }
                next.push(Size {
                    bytes: total.bytes + cell.bytes,
                    children: total.children + cell.children,
                    nulls: total.nulls || cell.nulls,
                });
            }
            std::mem::swap(&mut sizes, &mut next);
            count = count.checked_add(1).ok_or_else(|| overflow(py))?;
            Ok(true)
        })?;
        if count == 0 {
            break;
        }
        if !built.batches.is_empty() {
            built
                .descriptors
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
            built.descriptors.push(cx.charge(descriptors)?);
        }
        let mut extra = 0usize;
        if plan.target == ColumnarProvider::Polars {
            for (kind, size) in plan.kinds.iter().zip(&sizes) {
                let bytes = estimate_polars_bridge_bytes(&kind.dtype, count, size.children)
                    .ok_or_else(|| overflow(py))?;
                extra = extra.checked_add(bytes).ok_or_else(|| overflow(py))?;
            }
        }
        if extra != 0 {
            built
                .copies
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
            built.copies.push(ChargeToken::new(cx.charge(extra)?, live));
        }
        built
            .charges
            .try_reserve(
                plan.kinds
                    .len()
                    .checked_mul(4)
                    .ok_or_else(|| overflow(py))?,
            )
            .map_err(|_| errors::memory_error(py))?;
        let mut arrays = reserve(py, plan.kinds.len())?;
        for (index, (kind, size)) in plan.kinds.iter().zip(&sizes).enumerate() {
            let column = Column {
                cx: &cx,
                index,
                kind,
                size: *size,
                count,
            };
            let data = column.fill(start, &mut built.charges)?;
            arrays.push(make_array(data));
        }
        built
            .batches
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        built.batches.push(
            RecordBatch::try_new(plan.schema.clone(), arrays).map_err(|e| arrow_error(py, e))?,
        );
        built.row_count = built
            .row_count
            .checked_add(count)
            .ok_or_else(|| overflow(py))?;
    }
    Ok(built)
}
fn arrow_error(py: Python<'_>, e: arrow_schema::ArrowError) -> PyErr {
    errors::client_format(
        py,
        Code::InternalState,
        format_args!("cannot construct Arrow array: {e}"),
    )
}
fn transfer<T: ArrowNativeType>(
    b: Buffer<T>,
    charges: &mut Vec<Arc<ChargeToken>>,
    live: Option<&LiveCharges>,
) -> ArrowBuffer {
    let (values, reservation) = b.into_vec_and_reservation();
    let (buffer, token) = claim_buffer(values, reservation, live);
    if let Some(token) = token {
        charges.push(token);
    }
    buffer
}
struct Column<'a> {
    cx: &'a Context<'a>,
    index: usize,
    kind: &'a ColumnarKind,
    size: Size,
    count: usize,
}
const MISMATCH: ContentError = ContentError("field does not match the frozen result type");
fn bytes(v: V<'_>) -> Result<&[u8], ContentError> {
    match v {
        V::Bytes(raw) => Ok(raw),
        _ => Err(MISMATCH),
    }
}
fn integer(v: V<'_>, kind: Kind) -> Result<i128, ContentError> {
    let native = match v {
        V::Signed(n) => Some(Integer::Signed(n)),
        V::Unsigned(n) => Some(Integer::Unsigned(n)),
        _ => None,
    };
    let value = match kind {
        Kind::Year => {
            return Ok(i128::from(match native {
                Some(n) => decode::year_value(n)?,
                None => decode::year(bytes(v)?)?,
            }));
        }
        Kind::Bit { width, .. } => return Ok(i128::from(decode::bit(bytes(v)?, width)?)),
        Kind::Integer { unsigned, bits } => match native {
            Some(n) => decode::binary_integer(n, unsigned, bits)?,
            None => decode::integer(bytes(v)?, unsigned, bits)?,
        },
        _ => return Err(MISMATCH),
    };
    Ok(match value {
        Integer::Signed(n) => i128::from(n),
        Integer::Unsigned(n) => i128::from(n),
    })
}
fn temporal(v: V<'_>, kind: Kind) -> Result<i64, ContentError> {
    match kind {
        Kind::Datetime { .. } => {
            let (date, clock) = match v {
                V::Datetime {
                    year,
                    month,
                    day,
                    hour,
                    minute,
                    second,
                    microsecond,
                } => decode::datetime_components(
                    i32::from(year),
                    month,
                    day,
                    hour,
                    minute,
                    second,
                    microsecond,
                )?,
                _ => decode::datetime(bytes(v)?)?,
            };
            Ok(unix_microseconds(date, clock))
        }
        Kind::Time { duration } => {
            let us = match v {
                V::Duration(n) => decode::time_duration_microseconds(n)?,
                _ => decode::time(bytes(v)?)?,
            };
            if !duration {
                decode::time_clock_microseconds(us)?;
            }
            Ok(us)
        }
        _ => Err(MISMATCH),
    }
}
impl Column<'_> {
    fn fill(&self, mut rows: Rows<'_>, charges: &mut Vec<Arc<ChargeToken>>) -> PyResult<ArrayData> {
        let py = self.cx.py;
        let kind = self.kind.decode.kind;
        let dtype = &self.kind.dtype;
        let mut validity = if self.size.nulls && *dtype != D::Null {
            Some(self.cx.buffer::<u8>(self.count.div_ceil(8))?)
        } else {
            None
        };
        let mut visit = |emit: &mut dyn FnMut(Option<V<'_>>) -> PyResult<()>| -> PyResult<()> {
            let mut i = 0;
            rows.scan(py, self.count, |row| {
                self.cx.work(0)?;
                let result = row.value(py, self.index).and_then(|value| {
                    if let V::Bytes(raw) = value
                        && !matches!(
                            kind,
                            Kind::Text | Kind::Set | Kind::Vector | Kind::Geometry | Kind::Bytes
                        )
                    {
                        self.cx.work(raw.len())?;
                    }
                    let valid = !matches!(value, V::Null);
                    if let Some(bits) = &mut validity {
                        if i % 8 == 0 {
                            bits.push(0).map_err(|e| output::memory(py, e))?;
                        }
                        if valid {
                            bits.as_mut_slice()[i / 8] |= 1 << (i % 8);
                        }
                    }
                    emit(valid.then_some(value))
                });
                result.inspect_err(|e| note(py, row.absolute, self.index, e))?;
                i += 1;
                Ok(true)
            })
        };
        let data = ArrayData::builder(dtype.clone()).len(self.count);
        // Each branch chooses a native aligned allocation before visiting the column.
        macro_rules! fixed {
            ($ty:ty,$decode:expr) => {{
                let mut values = self.cx.buffer::<$ty>(self.count)?;
                let decode: &dyn Fn(V<'_>) -> Result<$ty, ContentError> = &$decode;
                visit(&mut |value| {
                    let n = match value {
                        Some(v) => decode(v).map_err(|e| invalid(py, e.0))?,
                        None => <$ty>::default(),
                    };
                    values.push(n).map_err(|e| output::memory(py, e))
                })?;
                data.add_buffer(transfer(values, charges, self.cx.live))
            }};
        }
        macro_rules! int {
            ($ty:ty) => {
                fixed!($ty, |v| <$ty>::try_from(integer(v, kind)?)
                    .map_err(|_| MISMATCH))
            };
        }
        let data = match dtype {
            D::Int8 => int!(i8),
            D::Int16 => int!(i16),
            D::Int32 => int!(i32),
            D::Int64 => int!(i64),
            D::UInt8 => int!(u8),
            D::UInt16 => int!(u16),
            D::UInt32 => int!(u32),
            D::UInt64 => int!(u64),
            D::Float32 => fixed!(f32, |v| match v {
                V::Float32(n) => decode::finite_f32(n),
                _ => decode::float32(bytes(v)?),
            }),
            D::Float64 => fixed!(f64, |v| match v {
                V::Float64(n) => decode::finite_f64(n),
                _ => {
                    let raw = bytes(v)?;
                    if matches!(kind, Kind::Decimal { .. }) {
                        decode::decimal(raw)?;
                    }
                    decode::float(raw)
                }
            }),
            D::Decimal128(p, s) => fixed!(i128, |v| decode::decimal_i128(bytes(v)?, *p, *s as u8)),
            D::Decimal256(p, s) => {
                fixed!(i256, |v| decode::decimal_i256_le(bytes(v)?, *p, *s as u8)
                    .map(i256::from_le_bytes))
            }
            D::Date32 => fixed!(i32, |v| {
                let date = match v {
                    V::Date { year, month, day } => {
                        decode::date_components(i32::from(year), month, day)?
                    }
                    _ => decode::date(bytes(v)?)?,
                };
                Ok(days_since_unix_epoch(date))
            }),
            D::Timestamp(..) | D::Time64(_) | D::Duration(_) => fixed!(i64, |v| temporal(v, kind)),
            D::Null => {
                visit(&mut |v| {
                    if v.is_some() {
                        Err(invalid(py, "non-NULL field in a NULL column"))
                    } else {
                        Ok(())
                    }
                })?;
                data
            }
            D::List(_) if matches!(kind, Kind::Vector) => {
                let mut offsets = self.offsets(self.count)?;
                let mut floats = self.cx.buffer::<f32>(self.size.children)?;
                visit(&mut |value| {
                    if let Some(v) = value {
                        let raw = bytes(v).map_err(|e| invalid(py, e.0))?;
                        for chunk in raw.chunks(CHUNK_BYTES) {
                            let elements = vector::elements(chunk).map_err(|e| invalid(py, e.0))?;
                            for n in elements {
                                floats
                                    .push(n.map_err(|e| invalid(py, e.0))?)
                                    .map_err(|e| output::memory(py, e))?;
                            }
                            self.cx.work(chunk.len())?;
                        }
                    }
                    offsets
                        .push(floats.len() as i32)
                        .map_err(|e| output::memory(py, e))
                })?;
                let child = ArrayData::builder(D::Float32)
                    .len(floats.len())
                    .add_buffer(transfer(floats, charges, self.cx.live))
                    .build()
                    .map_err(|e| arrow_error(py, e))?;
                data.add_buffer(transfer(offsets, charges, self.cx.live))
                    .add_child_data(child)
            }
            D::Binary | D::Utf8 | D::Struct(_) | D::List(_) => {
                let set = matches!(kind, Kind::Set);
                let geometry = matches!(kind, Kind::Geometry);
                let slots = if set { self.size.children } else { self.count };
                let mut offsets = self.offsets(slots)?;
                let mut payload = self.cx.buffer::<u8>(self.size.bytes)?;
                let mut parents = if set {
                    Some(self.offsets(self.count)?)
                } else {
                    None
                };
                let mut srids = if geometry {
                    Some(self.cx.buffer::<u32>(self.count)?)
                } else {
                    None
                };
                visit(&mut |value| {
                    let mut srid = 0;
                    if let Some(v) = value {
                        let mut raw = bytes(v).map_err(|e| invalid(py, e.0))?;
                        if matches!(kind, Kind::Text | Kind::Set) {
                            self.cx
                                .text(raw, self.kind.decode.text, set, |piece| match piece {
                                    Some(part) => payload
                                        .extend_from_slice(part)
                                        .map_err(|e| output::memory(py, e)),
                                    None => offsets
                                        .push(payload.len() as i32)
                                        .map_err(|e| output::memory(py, e)),
                                })?;
                        } else {
                            if geometry {
                                let parsed = output::geometry::validate_mysql_field(
                                    py,
                                    raw,
                                    self.cx.control,
                                )?;
                                srid = parsed.srid;
                                raw = &raw[parsed.wkb_offset..];
                            } else if let Kind::Bit { width, .. } = kind {
                                decode::bit(raw, width).map_err(|e| invalid(py, e.0))?;
                            }
                            for chunk in raw.chunks(CHUNK_BYTES) {
                                payload
                                    .extend_from_slice(chunk)
                                    .map_err(|e| output::memory(py, e))?;
                                self.cx.work(chunk.len())?;
                            }
                        }
                    }
                    if let Some(values) = &mut srids {
                        values.push(srid).map_err(|e| output::memory(py, e))?;
                    }
                    if let Some(parent) = &mut parents {
                        parent.push((offsets.len() - 1) as i32)
                    } else {
                        offsets.push(payload.len() as i32)
                    }
                    .map_err(|e| output::memory(py, e))
                })?;
                let offsets = transfer(offsets, charges, self.cx.live);
                let payload = transfer(payload, charges, self.cx.live);
                if let Some(parent) = parents {
                    let child = ArrayData::builder(D::Utf8)
                        .len(slots)
                        .add_buffer(offsets)
                        .add_buffer(payload)
                        .build()
                        .map_err(|e| arrow_error(py, e))?;
                    data.add_buffer(transfer(parent, charges, self.cx.live))
                        .add_child_data(child)
                } else if let Some(values) = srids {
                    let srid = ArrayData::builder(D::UInt32)
                        .len(slots)
                        .add_buffer(transfer(values, charges, self.cx.live))
                        .build()
                        .map_err(|e| arrow_error(py, e))?;
                    let wkb = ArrayData::builder(D::Binary)
                        .len(slots)
                        .add_buffer(offsets)
                        .add_buffer(payload)
                        .build()
                        .map_err(|e| arrow_error(py, e))?;
                    data.add_child_data(srid).add_child_data(wkb)
                } else {
                    data.add_buffer(offsets).add_buffer(payload)
                }
            }
            _ => return Err(invalid(py, "unsupported frozen column type")),
        };
        data.null_bit_buffer(validity.map(|b| transfer(b, charges, self.cx.live)))
            .build()
            .map_err(|e| arrow_error(py, e))
    }
    fn offsets(&self, n: usize) -> PyResult<Buffer<i32>> {
        let mut offsets = self
            .cx
            .buffer(n.checked_add(1).ok_or_else(|| overflow(self.cx.py))?)?;
        offsets.push(0).map_err(|e| output::memory(self.cx.py, e))?;
        Ok(offsets)
    }
}
