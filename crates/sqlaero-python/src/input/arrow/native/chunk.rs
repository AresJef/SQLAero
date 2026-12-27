//! Copy bounded primitive facts out of an owned C Data array before writing.

use super::{ArrayRef, TypeView, invalid};
use crate::input::cell::{ChunkWork, ProviderSink};
use arrow_array::{
    Array, BooleanArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_buffer::NullBuffer;
use arrow_schema::DataType;
use pyo3::prelude::*;
use sqlaero_transcode::value::{ChunkRef, Validity};
use std::num::NonZeroUsize;

const WINDOW: usize = 256;

pub(in crate::input::arrow) fn chunk_dtype(dtype: TypeView<'_>) -> bool {
    matches!(
        dtype.scalar(),
        Some(
            DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64
                | DataType::Float32
                | DataType::Float64
                | DataType::Boolean
        )
    )
}

pub(in crate::input::arrow) fn write_chunks(
    py: Python<'_>,
    array: &ArrayRef,
    local: usize,
    index: usize,
    length: usize,
    sink: &mut dyn ProviderSink,
    work: usize,
) -> PyResult<()> {
    if length == 0 {
        return Ok(());
    }
    let work = NonZeroUsize::new(work).ok_or_else(|| {
        crate::errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(
            py,
            "Arrow chunk has zero work per item",
        )
    })?;
    let work = ChunkWork::Uniform(work);
    macro_rules! primitive {
        ($type:ty, $plain:ident, $masked:ident, $convert:expr) => {{
            let values = array
                .as_any()
                .downcast_ref::<$type>()
                .ok_or_else(|| invalid(py, "Arrow primitive chunk physical type differs"))?;
            for offset in (0..length).step_by(WINDOW) {
                let count = (length - offset).min(WINDOW);
                let start = local + offset;
                let mut payload = [Default::default(); WINDOW];
                let mut bitmap = [0; WINDOW.div_ceil(8)];
                let present = copy_validity(values.nulls(), start, count, &mut bitmap);
                if let Some(validity) = present {
                    for (step, slot) in payload[..count].iter_mut().enumerate() {
                        if validity.is_valid(step) {
                            *slot = $convert(values.value(start + step));
                        }
                    }
                } else {
                    for (slot, &value) in payload
                        .iter_mut()
                        .zip(&values.values()[start..start + count])
                    {
                        *slot = $convert(value);
                    }
                }
                let payload = &payload[..count];
                let chunk = match present {
                    Some(validity) => ChunkRef::$masked(payload, validity).ok_or_else(|| {
                        invalid(py, "Arrow chunk validity does not cover its values")
                    })?,
                    None => ChunkRef::$plain(payload),
                };
                sink.write_chunk(py, index + offset, chunk, work)?;
            }
        }};
    }
    macro_rules! direct {
        ($type:ty, $plain:ident, $masked:ident) => {{
            let values = array
                .as_any()
                .downcast_ref::<$type>()
                .ok_or_else(|| invalid(py, "Arrow primitive chunk physical type differs"))?;
            if values.nulls().is_none() {
                // The imported array owns its immutable value buffer for the
                // duration of the drain. Keep the existing per-block work bound.
                for (offset, window) in values.values()[local..local + length]
                    .chunks(WINDOW)
                    .enumerate()
                {
                    sink.write_chunk(py, index + offset * WINDOW, ChunkRef::$plain(window), work)?;
                }
            } else {
                primitive!($type, $plain, $masked, std::convert::identity);
            }
        }};
    }
    match array.data_type().scalar() {
        Some(DataType::Int8) => primitive!(Int8Array, I64, masked_i64, i64::from),
        Some(DataType::Int16) => primitive!(Int16Array, I64, masked_i64, i64::from),
        Some(DataType::Int32) => primitive!(Int32Array, I64, masked_i64, i64::from),
        Some(DataType::Int64) => direct!(Int64Array, I64, masked_i64),
        Some(DataType::UInt8) => primitive!(UInt8Array, U64, masked_u64, u64::from),
        Some(DataType::UInt16) => primitive!(UInt16Array, U64, masked_u64, u64::from),
        Some(DataType::UInt32) => primitive!(UInt32Array, U64, masked_u64, u64::from),
        Some(DataType::UInt64) => direct!(UInt64Array, U64, masked_u64),
        Some(DataType::Float32) => primitive!(Float32Array, F64, masked_f64, f64::from),
        Some(DataType::Float64) => {
            direct!(Float64Array, F64, masked_f64)
        }
        Some(DataType::Boolean) => {
            let values = array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or_else(|| invalid(py, "Arrow boolean chunk physical type differs"))?;
            for offset in (0..length).step_by(WINDOW) {
                let count = (length - offset).min(WINDOW);
                let start = local + offset;
                let mut payload = [false; WINDOW];
                let mut bitmap = [0; WINDOW.div_ceil(8)];
                let validity = copy_validity(values.nulls(), start, count, &mut bitmap);
                for (step, slot) in payload[..count].iter_mut().enumerate() {
                    if validity.is_none_or(|validity| validity.is_valid(step)) {
                        *slot = values.value(start + step);
                    }
                }
                let chunk = if let Some(validity) = validity {
                    ChunkRef::masked_bool(&payload[..count], validity).ok_or_else(|| {
                        invalid(py, "Arrow boolean validity differs from its length")
                    })?
                } else {
                    ChunkRef::Bool(&payload[..count])
                };
                sink.write_chunk(py, index + offset, chunk, work)?;
            }
        }
        _ => return Err(invalid(py, "Arrow chunk schema is not primitive")),
    }
    Ok(())
}

fn copy_validity<'a>(
    nulls: Option<&NullBuffer>,
    start: usize,
    count: usize,
    bitmap: &'a mut [u8; WINDOW.div_ceil(8)],
) -> Option<Validity<'a>> {
    let source = nulls?.inner();
    let offset = source.offset() + start;
    let leading = offset % 8;
    let bytes = source.values();
    for (index, byte) in bitmap[..count.div_ceil(8)].iter_mut().enumerate() {
        let position = offset / 8 + index;
        let head = bytes[position] >> leading;
        let tail = if leading == 0 {
            0
        } else {
            bytes.get(position + 1).copied().unwrap_or(0) << (8 - leading)
        };
        *byte = head | tail;
    }
    Some(Validity::Bitmap(bitmap, 0))
}
