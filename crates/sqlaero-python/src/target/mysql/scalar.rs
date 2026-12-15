//! Read one scalar through the shared input registry and emit it to MySQL.

use super::sink::{self, emit};
use super::{text, unsupported};
use crate::control::WORK_BYTES;
use crate::control::checkpoint;
use crate::control::{self, Checkpoint};
use crate::errors;
use crate::input::{ScalarTypes, decimal, integer, primitive, scalar_source, standard};
use crate::target::json;
use pyo3::prelude::*;
use pyo3::types::PyTuple;
use sqlaero_core::bind::{
    Context,
    value::{CalendarComponents, TextSink, ValueError},
};
use sqlaero_core::protocol::framing::WireError;
use sqlaero_transcode::number::IntegerBuffer;
use sqlaero_transcode::value::{Consumer, ScalarRef};

/// Retain the scalar-only probe contract without treating a recognized
/// provider failure as an unsupported-type sentinel.
pub(crate) fn write(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    if try_write(types, value, output, context, budget)? {
        Ok(())
    } else {
        Err(unsupported(value))
    }
}

/// Read one supported exact scalar directly into the native request.
/// Approved tzinfo code executes only here, while attached to Python.
pub(crate) fn try_write(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<bool> {
    if try_write_primitive(value, output, context, budget)? {
        return Ok(true);
    }
    try_write_extended(types, value, output, context, budget, false)
}

/// Probe the shared primitive registry before testing structural types.
#[inline(always)]
pub(super) fn try_write_primitive(
    value: &Bound<'_, PyAny>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<bool> {
    let Some(source) = primitive::read(value)? else {
        return Ok(false);
    };
    let py = value.py();
    match source {
        primitive::Source::Native(value) if !matches!(value, ScalarRef::Bytes(_)) => {
            TextSink::write_value(output, value, context)
                .map_err(|error| sink::failure(py, error))?;
        }
        source => write_primitive(
            source,
            py,
            &mut TextSink::new(output),
            context,
            budget,
            true,
        )?,
    }
    Ok(true)
}

#[inline]
pub(super) fn is_exact_spatial_scalar(value: &Bound<'_, PyAny>) -> bool {
    value.is_exact_instance_of::<crate::output::geometry::Geometry>()
        || value.is_exact_instance_of::<crate::vector::Vector>()
}

pub(super) fn try_write_extended(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    prepared_preview: bool,
) -> PyResult<bool> {
    write_extended(
        types,
        value,
        &mut TextSink::new(output),
        context,
        budget,
        if prepared_preview {
            Mode::PreparedPreview
        } else {
            Mode::Text
        },
    )
}

/// Consume one scalar through the common recognition and protocol boundary.
pub(crate) fn write_native<S: sink::ParameterSink + ?Sized>(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    sink: &mut S,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    if try_write_native(types, value, sink, context, budget)? {
        Ok(())
    } else {
        Err(unsupported(value))
    }
}

pub(crate) fn try_write_native(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut (impl sink::ParameterSink + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<bool> {
    if let Some(source) = primitive::read(value)? {
        write_primitive(source, value.py(), output, context, budget, false)?;
        return Ok(true);
    }
    write_extended(types, value, output, context, budget, Mode::Native)
}

#[inline(always)]
fn write_primitive<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
    source: primitive::Source<'_, '_>,
    py: Python<'_>,
    output: &mut D,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    text_output: bool,
) -> PyResult<()> {
    match source {
        primitive::Source::Native(ScalarRef::Bytes(bytes)) => {
            binary(py, bytes, output, context, budget, text_output)
        }
        primitive::Source::Native(value) => emit(output, py, value, context),
        primitive::Source::Text(value) => text::mysql(value, output, context, budget),
        primitive::Source::WideInteger { value, overflow } => {
            integer::write_wide(value, overflow, output, context, budget, |error| {
                sink::failure(py, error)
            })
            .map(|_| ())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Text,
    Native,
    PreparedPreview,
}

/// Read through the single extended registry, then consume source facts.
#[inline(never)]
fn write_extended<D: sink::ParameterSink + ?Sized>(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut D,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    mode: Mode,
) -> PyResult<bool> {
    let py = value.py();
    // Exact standard types are disjoint from JSON and spatial wrappers.
    if let Some(source) = scalar_source::read_standard(types, value, false, budget)? {
        return consume_source(types, source, py, output, context, budget);
    }
    write_nonstandard(types, value, output, context, budget, mode)
}

// Keep provider discovery and wrapper dispatch out of the standard scalar frame.
#[inline(never)]
fn write_nonstandard(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut (impl sink::ParameterSink + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    mode: Mode,
) -> PyResult<bool> {
    let py = value.py();
    if let Ok(json) = value.cast_exact::<json::Json>() {
        super::json::write(json, types, output, context, budget, mode != Mode::Native)?;
        return Ok(true);
    }
    if is_exact_spatial_scalar(value) {
        return write_spatial(value, output, context, budget, mode);
    }
    if super::is_sql_structure(value) {
        return Ok(false);
    }
    let Some(source) = scalar_source::read_provider_or_subclass(types, value, false, budget)?
    else {
        return Ok(false);
    };
    consume_source(types, source, py, output, context, budget)
}

#[inline(always)]
fn consume_source(
    types: &ScalarTypes,
    source: scalar_source::Source<'_, '_>,
    py: Python<'_>,
    output: &mut (impl sink::ParameterSink + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<bool> {
    match source {
        scalar_source::Source::Native(value) => emit(output, py, value, context)?,
        scalar_source::Source::Decimal(value) => {
            write_decimal(types, value, output, context, budget)?;
        }
        scalar_source::Source::StructTime(value) => {
            write_struct_time(types, value, output, context, budget)?;
        }
    }
    Ok(true)
}

#[cold]
#[inline(never)]
fn write_spatial(
    value: &Bound<'_, PyAny>,
    output: &mut (impl sink::ParameterSink + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    mode: Mode,
) -> PyResult<bool> {
    let py = value.py();
    let failure = |error| sink::failure(py, error);
    if let Ok(geometry) = value.cast_exact::<crate::output::geometry::Geometry>() {
        // Nested preview operands write text inside an already counted slot.
        if mode == Mode::PreparedPreview {
            return Err(failure(ValueError::UnsupportedCapability(concat!(
                "GEOMETRY parameters are not supported in MySQL prepared statements; ",
                "pass WKB bytes and SRID to ST_GeomFromWKB(%s, %s, 'axis-order=long-lat') ",
                "or use a text cursor"
            ))));
        }
        let (srid, wkb) = geometry.get().srid_and_wkb();
        checkpoint(py, budget)?;
        output
            .geometry_start(srid, wkb.len(), context)
            .map_err(failure)?;
        for chunk in wkb.chunks(WORK_BYTES) {
            control::bytes(py, budget, chunk.len().saturating_mul(2))?;
            output.geometry_fragment(chunk, context).map_err(failure)?;
        }
        output.geometry_end(context).map_err(failure)?;
        return Ok(true);
    }
    let vector = value.cast_exact::<crate::vector::Vector>()?;
    const CHUNK_BYTES: usize = 4096;
    let raw = vector.get().raw_bytes();
    control::bytes(py, budget, raw.len())?;
    if output
        .try_write_vector_native(raw, context)
        .map_err(failure)?
    {
        return Ok(true);
    }
    for chunk in raw.chunks(CHUNK_BYTES) {
        control::bytes(py, budget, chunk.len())?;
        if sqlaero_core::result::vector::has_subnormal(chunk) {
            return Err(failure(ValueError::UnsupportedCapability(concat!(
                "MySQL 9.7 text STRING_TO_VECTOR does not support subnormal float32 values; ",
                "use prepared=True for native binary VECTOR binding"
            ))));
        }
    }
    output.vector_start(raw.len(), context).map_err(failure)?;
    for chunk in raw.chunks(CHUNK_BYTES) {
        control::bytes(py, budget, chunk.len().saturating_mul(4))?;
        output.vector_fragment(chunk, context).map_err(failure)?;
    }
    output.vector_end(context).map_err(failure)?;
    Ok(true)
}

// Keep the Decimal snapshot and renderer in their own stack frame.
#[inline(never)]
fn write_decimal(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut (impl sink::ParameterSink + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    let py = value.py();
    types.decimal().read(value, budget, |source| {
        let (header, digits) = (source.header, source.digits);
        decimal::consume(py, source, output, context, budget, |error| {
            let error = sink::failure(py, error);
            if error.is_instance_of::<errors::DataError>(py) {
                decimal::attach_preview_note(py, &error, header, digits);
            }
            error
        })
    })
}

#[inline(never)]
fn write_struct_time(
    types: &ScalarTypes,
    value: &Bound<'_, PyTuple>,
    output: &mut (impl sink::ParameterSink + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    let py = value.py();
    let offset_seconds = standard::read_struct_time_offset(types, value, budget)?;
    let mut compact: [IntegerBuffer; 6] = std::array::from_fn(|_| IntegerBuffer::new());
    let mut wide: [Vec<u8>; 6] = std::array::from_fn(|_| Vec::new());
    let mut parts = [&[][..]; 6];
    let mut buffers = compact.iter_mut().zip(&mut wide);
    standard::for_each_calendar_component(value, budget, |index, slot| {
        let (compact, wide) = buffers.next().ok_or_else(|| {
            errors::internal_state(py, "struct_time has more than six calendar components")
        })?;
        parts[index] = match slot {
            standard::CalendarSlot::NonNegative(number) => {
                let digits = compact.format(number).as_bytes();
                // Stop here before another slot can invoke its integer protocol.
                if digits.len() > context.limit {
                    return Err(errors::wire(
                        py,
                        WireError::Limit {
                            required: digits.len(),
                            limit: context.limit,
                        },
                    ));
                }
                digits
            }
            standard::CalendarSlot::WidePositive { value, overflow } => {
                integer::write_wide(
                    value,
                    overflow,
                    &mut TextSink::new(wide),
                    context,
                    budget,
                    |error| sink::failure(py, error),
                )?;
                wide.as_slice()
            }
        };
        Ok(())
    })?;
    output
        .write_calendar_components(
            CalendarComponents {
                parts: &parts,
                offset_seconds,
            },
            context,
        )
        .map_err(|error| sink::failure(py, error))
}

#[inline(never)]
fn binary(
    py: Python<'_>,
    source: &[u8],
    output: &mut (impl Consumer<Context = Context, Error = ValueError> + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    text_output: bool,
) -> PyResult<()> {
    let failure = |error| sink::failure(py, error);
    if source.len() <= WORK_BYTES {
        if text_output {
            control::bytes(py, budget, source.len().saturating_mul(2))?;
        } else {
            checkpoint(py, budget)?;
        }
        output
            .write(ScalarRef::Bytes(source), context)
            .map_err(failure)?;
    } else {
        checkpoint(py, budget)?;
        output.bytes_start(source.len(), context).map_err(failure)?;
        for chunk in source.chunks(WORK_BYTES) {
            checkpoint(py, budget)?;
            output.bytes_fragment(chunk, context).map_err(failure)?;
        }
        output.bytes_end(context).map_err(failure)?;
    }
    if !text_output {
        checkpoint(py, budget)?;
    }
    Ok(())
}
