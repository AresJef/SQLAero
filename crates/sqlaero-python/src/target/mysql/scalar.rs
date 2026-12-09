//! Read one scalar through the shared input registry and emit it to MySQL.

use super::sink::{self, emit};
use crate::input::{
    ScalarTypes, WORK_BYTES, checkpoint,
    control::{self, Checkpoint},
    decimal, integer, primitive, scalar_source, standard, unicode, unsupported,
};
use crate::target::json;
use pyo3::prelude::*;
use sqlaero_core::bind::{
    Context,
    value::{TextSink, ValueError},
};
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
    try_write_to(
        types,
        value,
        &mut TextSink::new(output),
        context,
        budget,
        true,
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
    try_write_to(types, value, output, context, budget, false)
}

#[inline(always)]
fn try_write_to<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut D,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    text_output: bool,
) -> PyResult<bool> {
    let py = value.py();
    if let Some(source) = primitive::read(value)? {
        match source {
            primitive::Source::Native(ScalarRef::Bytes(bytes)) => {
                binary(py, bytes, output, context, budget, text_output)?;
            }
            primitive::Source::Native(value) => emit(output, py, value, context)?,
            primitive::Source::Text(value) => unicode::mysql(value, output, context, budget)?,
            primitive::Source::WideInteger { value, overflow } => {
                integer::write_wide(value, overflow, output, context, budget, |error| {
                    sink::failure(py, error)
                })?;
            }
        }
        return Ok(true);
    }
    write_extended(types, value, output, context, budget, text_output)
}

/// Read through the single extended registry, then consume source facts.
#[inline(never)]
fn write_extended<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    output: &mut D,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    text_output: bool,
) -> PyResult<bool> {
    let py = value.py();
    let Some(source) = scalar_source::read(types, value, false, budget)? else {
        return Ok(false);
    };
    match source {
        scalar_source::Source::Native(value) => emit(output, py, value, context)?,
        scalar_source::Source::Decimal(value) => {
            types.decimal().read(value, budget, |source| {
                let (header, digits) = (source.header, source.digits);
                decimal::consume(py, source, output, context, budget, |error| {
                    let error = sink::failure(py, error);
                    decimal::note(py, &error, header, digits);
                    error
                })
            })?;
        }
        scalar_source::Source::StructTime(value) => {
            standard::struct_time(
                value,
                types.struct_time_offset_name(py),
                context,
                budget,
                |parts| emit(output, py, parts, context),
            )?;
        }
        scalar_source::Source::Json(value) => {
            json::mysql(value, types, output, context, budget, text_output)?
        }
    }
    Ok(true)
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
