//! Encode Python and native text for the MySQL target and report codec errors.

use super::sink;
use crate::control::{self, Checkpoint, WORK_BYTES, check, checkpoint};
use crate::errors;
use crate::input::unicode::{self, TextFailure, TextPart};
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_core::bind::{Context, value::ValueError};
use sqlaero_core::charset::codec::CodecError;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_transcode::value::{Consumer, ScalarRef};

/// Encode Python SQL source without quoting, using the same bounded reader as
/// ordinary values. The request belongs to the caller until encoding succeeds.
pub(crate) fn sql(
    source: &Bound<'_, PyString>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    python_text(source, context, budget, |text| {
        context.codec.encode(text, output, context.limit)
    })
}

/// Bound the encoded source before lexing. Each two-byte directive can
/// shrink to one byte. An unbound PREPARE preserves every byte after its opcode.
pub(super) fn template_sql(
    source: &Bound<'_, PyString>,
    output: &mut Vec<u8>,
    context: &Context,
    bound: bool,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    use sqlaero_core::protocol::framing::WireError;
    let limit = context.limit;
    let ceiling = if bound {
        limit.saturating_mul(2)
    } else {
        limit.saturating_sub(1)
    };
    python_text(source, context, budget, |text| {
        match context.codec.encode(text, output, ceiling) {
            Err(CodecError::Wire(WireError::Limit { required, .. })) => {
                let minimum = if bound {
                    required.div_ceil(2)
                } else {
                    required
                };
                Err(CodecError::Wire(WireError::Limit {
                    required: minimum.saturating_add(1),
                    limit,
                }))
            }
            result => result,
        }
    })
}

/// Write the contents of an already opened identifier.
pub(super) fn identifier(
    source: &Bound<'_, PyString>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    python_text(source, context, budget, |text| {
        context
            .codec
            .identifier_fragment(text, output, context.limit)
    })
}

fn python_text(
    source: &Bound<'_, PyString>,
    context: &Context,
    budget: &dyn Checkpoint,
    mut write: impl FnMut(&str) -> Result<(), CodecError>,
) -> PyResult<()> {
    let py = source.py();
    let encoding = context.codec.name();
    let mut window = String::new();
    let mut position = 0;
    let mut encode = |text: &str, position: usize| {
        if text.is_empty() {
            return Ok(());
        }
        write(text).map_err(|error| {
            let position = position + encode_position(text, &error);
            (error, position)
        })
    };
    unicode::read_text(
        source,
        &mut encode,
        budget,
        encoding,
        |encode, text| encode(text, 0),
        |encode, part| {
            match part {
                TextPart::Fragment(_, mut text) => {
                    // Keep the codec byte windows so packet-limit errors
                    // retain the same required byte count.
                    while text.len() >= WORK_BYTES - window.len() {
                        let end = text.floor_char_boundary(WORK_BYTES - window.len());
                        sqlaero_transcode::buffer::append_text(
                            &mut window,
                            &text[..end],
                            WORK_BYTES,
                        )
                        .map_err(|_| TextFailure::Python(errors::memory_error(py)))?;
                        encode(&window, position).map_err(TextFailure::CheckSurrogateFirst)?;
                        position += window.chars().count();
                        window.clear();
                        text = &text[end..];
                    }
                    sqlaero_transcode::buffer::append_text(&mut window, text, WORK_BYTES)
                        .map_err(|_| TextFailure::Python(errors::memory_error(py)))
                }
                TextPart::End(_) => {
                    encode(&window, position).map_err(TextFailure::CheckSurrogateFirst)
                }
                TextPart::Start => Ok(()),
            }
        },
        |(error, position)| codec_failure(source, encoding, error, position),
    )
}

/// Encode Python text through the selected MySQL consumer.
#[inline(never)]
pub(crate) fn mysql(
    source: &Bound<'_, PyString>,
    output: &mut (impl Consumer<Context = Context, Error = ValueError> + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    unicode::write(
        source,
        output,
        context,
        budget,
        context.codec.name(),
        |error, start, fragment| value_error(source, context, error, start, fragment),
    )
}

fn encode_position(text: &str, error: &CodecError) -> usize {
    match error {
        CodecError::Encode { offset, .. } => text[..*offset].chars().count(),
        _ => 0,
    }
}

/// Encode unquoted native SQL source into the existing request, without a
/// command byte or a Python string on the successful path. The caller owns
/// execution and supplies one unchanged deadline for all initialization units.
pub(crate) fn sql_utf8(
    py: Python<'_>,
    source: &str,
    request: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    check(py, budget)?;
    let mut start = 0;
    while start < source.len() {
        let end = source.floor_char_boundary(start.saturating_add(WORK_BYTES).min(source.len()));
        context
            .codec
            .encode(&source[start..end], request, context.limit)
            .map_err(|error| native_codec_error(py, source, context, error, start, Some(budget)))?;
        check(py, budget)?;
        start = end;
    }
    Ok(())
}

/// Retain full original character coordinates for native UTF-8 sources. The
/// exception's source object is allocated only when encoding actually fails.
fn native_codec_error(
    py: Python<'_>,
    source: &str,
    context: &Context,
    error: CodecError,
    base: usize,
    budget: Option<&dyn Checkpoint>,
) -> PyErr {
    let unlimited = control::Control::unlimited();
    let source_control = budget.unwrap_or(&unlimited);
    match error {
        CodecError::Encode { offset, point } => {
            match unicode::from_utf8(py, source, source_control) {
                Ok(original) => codec_error(
                    &original,
                    source,
                    context.codec.name(),
                    CodecError::Encode {
                        offset: base + offset,
                        point,
                    },
                    Some(source_control),
                ),
                Err(error) => error,
            }
        }
        CodecError::Wire(error) => errors::wire(py, error),
        CodecError::Decode { .. } => {
            errors::builtin_format::<pyo3::exceptions::PyValueError>(py, format_args!("{error}"))
        }
        CodecError::Unavailable => errors::client_format(
            py,
            ClientErrorCode::UnsupportedCharset,
            format_args!("{error}"),
        ),
    }
}

/// Encode native UTF-8 content through the same codec and checked work windows.
/// A Python string is constructed only if the codec needs its error payload.
pub(crate) fn text_utf8(
    py: Python<'_>,
    source: &str,
    output: &mut (impl Consumer<Context = Context, Error = ValueError> + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    let convert_error = |error: ValueError, start: usize| -> PyErr {
        match error {
            ValueError::Encoding(error) => {
                native_codec_error(py, source, context, error, start, budget)
            }
            error => sink::failure(py, error),
        }
    };
    if source.len() <= WORK_BYTES {
        control::bytes(py, budget, source.len())?;
        return output
            .write(ScalarRef::Text(source), context)
            .map_err(|error| convert_error(error, 0));
    }
    checkpoint(py, budget)?;
    output
        .text_start(Some(source.len()), context)
        .map_err(|error| convert_error(error, 0))?;
    unicode::native_fragments(py, source, budget, |start, text| {
        output
            .text_fragment(text, context)
            .map_err(|error| convert_error(error, start))
    })?;
    output
        .text_end(context)
        .map_err(|error| convert_error(error, 0))
}

pub(crate) fn codec_error(
    source: &Bound<'_, PyString>,
    text: &str,
    encoding: &str,
    error: CodecError,
    budget: Option<&dyn Checkpoint>,
) -> PyErr {
    let position = match error {
        CodecError::Encode { offset, .. } => {
            match unicode::char_position_at_byte(source.py(), text, offset, budget) {
                Ok(position) => position,
                Err(error) => return error,
            }
        }
        _ => 0,
    };
    codec_failure(source, encoding, error, position)
}

/// Preserve scalar-value error policy while translating a fragment offset.
fn value_error(
    source: &Bound<'_, PyString>,
    context: &Context,
    error: ValueError,
    start: usize,
    fragment: &str,
) -> PyErr {
    match error {
        ValueError::Encoding(error @ CodecError::Encode { .. }) => {
            let position = start + encode_position(fragment, &error);
            codec_failure(source, context.codec.name(), error, position)
        }
        error => sink::failure(source.py(), error),
    }
}

pub(super) fn codec_failure(
    source: &Bound<'_, PyString>,
    encoding: &str,
    error: CodecError,
    position: usize,
) -> PyErr {
    let py = source.py();
    match error {
        CodecError::Encode { point, .. } => {
            match errors::message(
                py,
                format_args!("character U+{point:04X} is not representable in MySQL {encoding}"),
            ) {
                Ok(reason) => {
                    unicode::encode_error(source, encoding, position, position + 1, &reason)
                }
                Err(error) => error,
            }
        }
        CodecError::Wire(error) => errors::wire(py, error),
        CodecError::Decode { .. } => {
            errors::builtin_format::<pyo3::exceptions::PyValueError>(py, format_args!("{error}"))
        }
        CodecError::Unavailable => errors::client_format(
            py,
            ClientErrorCode::UnsupportedCharset,
            format_args!("{error}"),
        ),
    }
}
