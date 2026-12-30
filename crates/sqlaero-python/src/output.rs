//! Final Python values from prepared native fields; no Python decoder loops.

#![deny(unsafe_code)]

pub(crate) mod columnar;
pub(crate) mod geometry;

use crate::control::{self, Checkpoint, WORK_BYTES};
use crate::py_util::{
    DirectUnicode, bytes, codepoints, float_f64, int_i64, int_u64, int_u128, tuple_from_ready_vec,
};
use crate::{errors, json, types::OutputTypes};

use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDateTime, PyDelta, PyString, PyTime, PyTuple};
use sqlaero_core::charset::{codec::CodecError, output::OutputCodec};
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::memory::{Buffer, MemoryError, Scope};
use sqlaero_core::result::decode::{self, ContentError, Integer, Kind, Plan};
use std::sync::Arc;

/// Publish an exact native count without an infallible host conversion. The
/// common range uses one scalar constructor; larger sums use a stack buffer.
pub(crate) fn count<'py>(py: Python<'py>, value: u128) -> PyResult<Bound<'py, PyAny>> {
    int_u128(py, value).map(Bound::into_any)
}

/// Materialize a saved optional counter with the same checked constructor.
pub(crate) fn optional_count<'py>(
    py: Python<'py>,
    value: Option<u128>,
) -> PyResult<Bound<'py, PyAny>> {
    value.map_or_else(|| Ok(py.None().into_bound(py)), |value| count(py, value))
}

/// Materialize an already interpreted native binary field under its saved plan.
/// The byte view is borrowed only for this attached call; final values own their
/// Python storage before the caller may release or advance the row owner.
pub(crate) fn value<'py>(
    py: Python<'py>,
    value: sqlaero_core::result::value::FieldValue<'_>,
    plan: Plan,
    types: &OutputTypes,
    scope: Option<&Arc<Scope>>,
) -> PyResult<Bound<'py, PyAny>> {
    value_checked(py, value, plan, types, scope, None)
}

pub(crate) fn value_checked<'py>(
    py: Python<'py>,
    value: sqlaero_core::result::value::FieldValue<'_>,
    plan: Plan,
    types: &OutputTypes,
    scope: Option<&Arc<Scope>>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyAny>> {
    use sqlaero_core::result::value::FieldValue;
    match value {
        FieldValue::Null => Ok(py.None().into_bound(py)),
        FieldValue::Bytes(data) => field_checked(py, data, plan, types, scope, control),
        FieldValue::Signed(number) => binary_integer(py, Integer::Signed(number), plan.kind),
        FieldValue::Unsigned(number) => binary_integer(py, Integer::Unsigned(number), plan.kind),
        FieldValue::Float32(number) if matches!(plan.kind, Kind::Float32) => {
            binary_float(py, f64::from(number))
        }
        FieldValue::Float64(number) if matches!(plan.kind, Kind::Float64) => {
            binary_float(py, number)
        }
        FieldValue::Duration(microseconds) => match plan.kind {
            Kind::Time { duration } => {
                let value = decode::time_duration_microseconds(microseconds)
                    .map_err(|error| content(py, error))?;
                time_value(py, value, duration)
            }
            _ => Err(inconsistent_binary(py)),
        },
        FieldValue::Date { year, month, day } => match plan.kind {
            Kind::Date { strict } => match decode::date_components(i32::from(year), month, day) {
                Ok(date) => PyDate::new(py, date.year, date.month, date.day).map(Bound::into_any),
                Err(error) if strict => Err(content(py, error)),
                Err(_) => calendar_fallback(py, value, plan.fractional_seconds_precision),
            },
            _ => Err(inconsistent_binary(py)),
        },
        FieldValue::Datetime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            microsecond,
        } => match plan.kind {
            Kind::Datetime { strict } => match decode::datetime_components(
                i32::from(year),
                month,
                day,
                hour,
                minute,
                second,
                microsecond,
            ) {
                Ok((date, clock)) => PyDateTime::new(
                    py,
                    date.year,
                    date.month,
                    date.day,
                    clock.hour,
                    clock.minute,
                    clock.second,
                    clock.microsecond,
                    None,
                )
                .map(Bound::into_any),
                Err(error) if strict => Err(content(py, error)),
                Err(_) => calendar_fallback(py, value, plan.fractional_seconds_precision),
            },
            _ => Err(inconsistent_binary(py)),
        },
        _ => Err(inconsistent_binary(py)),
    }
}

fn calendar_fallback<'py>(
    py: Python<'py>,
    value: sqlaero_core::result::value::FieldValue<'_>,
    precision: Option<u8>,
) -> PyResult<Bound<'py, PyAny>> {
    use sqlaero_core::result::value::FieldValue;
    let (year, month, day, clock) = match value {
        FieldValue::Date { year, month, day } => (year, month, day, None),
        FieldValue::Datetime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            microsecond,
        } => (year, month, day, Some((hour, minute, second, microsecond))),
        _ => return Err(inconsistent_binary(py)),
    };
    // Invalid calendars retain received components, but canonical MySQL display
    // cannot silently truncate an over-wide field or invent a different shape.
    if year > 9999
        || month > 99
        || day > 99
        || clock.is_some_and(|(hour, minute, second, microsecond)| {
            hour > 99 || minute > 99 || second > 99 || microsecond > 999_999
        })
    {
        let reason = "binary calendar components do not fit canonical MySQL display";
        return Err(match clock {
            None => errors::client_format(
                py,
                ClientErrorCode::DecodeContent,
                format_args!("{reason} (year={year}, month={month}, day={day})"),
            ),
            Some((hour, minute, second, microsecond)) => errors::client_format(
                py,
                ClientErrorCode::DecodeContent,
                format_args!(
                    "{reason} (year={year}, month={month}, day={day}, hour={hour}, minute={minute}, second={second}, microsecond={microsecond})"
                ),
            ),
        });
    }
    let rendered = match clock {
        None => errors::message(py, format_args!("{year:04}-{month:02}-{day:02}"))?,
        Some((hour, minute, second, microsecond)) => {
            let precision = precision.filter(|precision| *precision <= 6).ok_or_else(||
                errors::client_format(py, ClientErrorCode::DecodeContent,
                    format_args!("binary datetime fallback requires trustworthy fractional-second precision")))?;
            let divisor = 10_u32.pow(u32::from(6 - precision));
            if !microsecond.is_multiple_of(divisor) {
                return Err(errors::client_format(
                    py,
                    ClientErrorCode::DecodeContent,
                    format_args!(
                        "binary datetime fraction {microsecond} cannot be represented losslessly with declared precision {precision}"
                    ),
                ));
            }
            if precision == 0 {
                errors::message(
                    py,
                    format_args!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"),
                )?
            } else {
                let fraction = microsecond / divisor;
                let width = usize::from(precision);
                errors::message(
                    py,
                    format_args!(
                        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{fraction:0width$}"
                    ),
                )?
            }
        }
    };
    PyString::from_bytes(py, rendered.as_bytes()).map(Bound::into_any)
}

fn inconsistent_binary(py: Python<'_>) -> PyErr {
    errors::client(
        py,
        ClientErrorCode::InternalState,
        "native binary value disagrees with the prepared column plan",
    )
}

fn integer_object<'py>(py: Python<'py>, value: Integer) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Integer::Signed(value) => int_i64(py, value),
        Integer::Unsigned(value) => int_u64(py, value),
    }
    .map(Bound::into_any)
}

fn binary_float(py: Python<'_>, number: f64) -> PyResult<Bound<'_, PyAny>> {
    let number = decode::finite_f64(number).map_err(|error| content(py, error))?;
    float_f64(py, number).map(Bound::into_any)
}

fn binary_integer<'py>(py: Python<'py>, value: Integer, kind: Kind) -> PyResult<Bound<'py, PyAny>> {
    let number = match kind {
        Kind::Year => decode::year_value(value).map(|year| Integer::Unsigned(u64::from(year))),
        Kind::Integer {
            unsigned,
            bits: bits @ (8 | 16 | 24 | 32 | 64),
        } if unsigned == matches!(value, Integer::Unsigned(_)) => {
            decode::binary_integer(value, unsigned, bits)
        }
        _ => return Err(inconsistent_binary(py)),
    };
    integer_object(py, number.map_err(|error| content(py, error))?)
}

fn time_value<'py>(py: Python<'py>, value: i64, duration: bool) -> PyResult<Bound<'py, PyAny>> {
    const DAY: i64 = 86_400_000_000;
    if duration {
        let days = value.div_euclid(DAY);
        let rest = value.rem_euclid(DAY);
        // The validated MySQL TIME range proves all constructor widths.
        PyDelta::new(
            py,
            days as i32,
            (rest / 1_000_000) as i32,
            (rest % 1_000_000) as i32,
            false,
        )
        .map(Bound::into_any)
    } else {
        let value = decode::time_clock_microseconds(value).map_err(|error| content(py, error))?;
        PyTime::new(
            py,
            (value / 3_600_000_000) as u8,
            (value / 60_000_000 % 60) as u8,
            (value / 1_000_000 % 60) as u8,
            (value % 1_000_000) as u32,
            None,
        )
        .map(Bound::into_any)
    }
}

pub(crate) fn memory(py: Python<'_>, error: impl std::borrow::Borrow<MemoryError>) -> PyErr {
    match error.borrow() {
        MemoryError::Allocation(_) => errors::memory_error(py),
        error => errors::client_format(py, ClientErrorCode::ResourceLimit, format_args!("{error}")),
    }
}
fn content(py: Python<'_>, error: ContentError) -> PyErr {
    errors::client(py, ClientErrorCode::DecodeContent, error.0)
}
pub(crate) fn unknown_collation(py: Python<'_>, id: u16) -> PyErr {
    errors::client_format(
        py,
        ClientErrorCode::UnsupportedCharset,
        format_args!("cannot decode text with unknown MySQL collation ID {id}"),
    )
}

pub(crate) fn unicode_decode_error(
    py: Python<'_>,
    data: &[u8],
    codec: OutputCodec,
    start: usize,
    end: usize,
    reason: &[u8],
    control: Option<&dyn Checkpoint>,
) -> PyErr {
    errors::unicode_decode_error_checked(py, data, codec, start, end, reason, control)
        .unwrap_or_else(|error| error)
}

fn conversion_error(py: Python<'_>, error: CodecError) -> PyErr {
    match error {
        CodecError::Wire(error) => errors::wire(py, error),
        CodecError::Unavailable => errors::client(
            py,
            ClientErrorCode::UnsupportedCharset,
            "output charset conversion is unavailable",
        ),
        CodecError::Encode { .. } | CodecError::Decode { .. } => {
            errors::client_format(py, ClientErrorCode::DecodeContent, format_args!("{error}"))
        }
    }
}

pub(crate) fn points(
    py: Python<'_>,
    data: &[u8],
    codec: OutputCodec,
    strict: bool,
    scope: Option<&Arc<Scope>>,
) -> PyResult<Buffer<u32>> {
    points_checked(py, data, codec, strict, scope, None)
}

fn points_checked(
    py: Python<'_>,
    data: &[u8],
    codec: OutputCodec,
    strict: bool,
    scope: Option<&Arc<Scope>>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Buffer<u32>> {
    if let OutputCodec::Unknown(id) = codec {
        return Err(unknown_collation(py, id));
    }
    let mut values = scope.map_or_else(Buffer::new, Buffer::tracked);
    if codec.is_single_byte() {
        values
            .reserve_exact(data.len())
            .map_err(|error| memory(py, error))?;
    }
    let mut position = 0;
    let mut checkpoint = 64 * 1024;
    while position < data.len() {
        match codec.point(data, position) {
            Ok((point, end)) => {
                values
                    .push(u32::from(point))
                    .map_err(|error| memory(py, error))?;
                position = end;
            }
            Err(CodecError::Decode { start, .. }) if !strict && data[start] >= 128 => {
                values
                    .push(0xdc00 + u32::from(data[start]))
                    .map_err(|error| memory(py, error))?;
                // The recovery retains this raw byte. Reconsider the following
                // byte in its real encoding rather than discarding an interval.
                position = start + 1;
            }
            Err(CodecError::Decode { start, end }) => {
                return Err(unicode_decode_error(
                    py,
                    data,
                    codec,
                    start,
                    end,
                    b"invalid or incomplete byte sequence",
                    control,
                ));
            }
            Err(error) => return Err(conversion_error(py, error)),
        }
        if position >= checkpoint {
            control::checkpoint(py, control)?;
            checkpoint = position.saturating_add(64 * 1024);
        }
    }
    Ok(values)
}

/// Materialize one final str. UTF-8/ASCII/byte-valued text uses CPython's
/// direct native constructors. Other MySQL mappings retain a charged bounded
/// scalar buffer, never an intermediate Python str/bytes or replacement codec.
pub(crate) fn text<'py>(
    py: Python<'py>,
    data: &[u8],
    codec: OutputCodec,
    strict: bool,
    scope: Option<&Arc<Scope>>,
) -> PyResult<Bound<'py, PyString>> {
    text_checked(py, data, codec, strict, scope, None)
}

fn text_checked<'py>(
    py: Python<'py>,
    data: &[u8],
    codec: OutputCodec,
    strict: bool,
    scope: Option<&Arc<Scope>>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyString>> {
    let encoding = match codec {
        OutputCodec::Utf8(_) => DirectUnicode::Utf8,
        OutputCodec::Ascii(_) => DirectUnicode::Ascii,
        OutputCodec::ByteValues(_) => DirectUnicode::Latin1,
        _ => {
            return codepoints(
                py,
                &points_checked(py, data, codec, strict, scope, control)?,
            );
        }
    };
    crate::py_util::decode_unicode(
        py,
        data,
        encoding,
        if strict {
            c"strict"
        } else {
            c"surrogateescape"
        },
    )
}

fn invalid_json(py: Python<'_>, cause: PyErr) -> PyResult<PyErr> {
    let error = errors::client_checked(py, ClientErrorCode::DecodeContent, "invalid JSON result")?;
    error.set_cause(py, Some(cause));
    Ok(error)
}

fn visit_json_points(
    py: Python<'_>,
    data: &[u8],
    codec: OutputCodec,
    control: Option<&dyn Checkpoint>,
    mut emit: impl FnMut(char) -> PyResult<()>,
) -> PyResult<()> {
    let mut position = 0;
    let mut checkpoint = 64 * 1024;
    while position < data.len() {
        let (point, end) = match codec.point(data, position) {
            Ok(point) => point,
            Err(CodecError::Decode { start, end }) => {
                let cause = errors::unicode_decode_error_checked(
                    py,
                    data,
                    codec,
                    start,
                    end,
                    b"invalid or incomplete byte sequence",
                    control,
                )?;
                return Err(invalid_json(py, cause)?);
            }
            Err(error) => return Err(conversion_error(py, error)),
        };
        emit(point)?;
        position = end;
        if position >= checkpoint {
            control::checkpoint(py, control)?;
            checkpoint = position.saturating_add(64 * 1024);
        }
    }
    Ok(())
}

#[inline(never)]
fn json_value<'py>(
    py: Python<'py>,
    data: &[u8],
    codec: OutputCodec,
    scope: Option<&Arc<Scope>>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut converted;
    let input = if matches!(codec, OutputCodec::Utf8(_)) {
        data
    } else if matches!(codec, OutputCodec::Ascii(_)) {
        for (index, chunk) in data.chunks(WORK_BYTES).enumerate() {
            if !chunk.is_ascii()
                && let Some(offset) = chunk.iter().position(|byte| !byte.is_ascii())
            {
                let start = index * WORK_BYTES + offset;
                let cause = errors::unicode_decode_error_checked(
                    py,
                    data,
                    codec,
                    start,
                    start + 1,
                    b"ordinal not in range(128)",
                    control,
                )?;
                return Err(invalid_json(py, cause)?);
            }
            if chunk.len() == WORK_BYTES {
                control::checkpoint(py, control)?;
            }
        }
        data
    } else {
        converted = scope.map_or_else(Buffer::new, Buffer::tracked);
        // Only transcoded inputs need a sizing pass. Source byte lengths
        // are neither upper nor lower bounds for the UTF-8 output.
        let mut bytes = 0usize;
        visit_json_points(py, data, codec, control, |point| {
            bytes = bytes
                .checked_add(point.len_utf8())
                .ok_or_else(|| errors::memory_error(py))?;
            Ok(())
        })?;
        converted
            .reserve_exact(bytes)
            .map_err(|error| memory(py, error))?;
        visit_json_points(py, data, codec, control, |point| {
            let mut storage = [0; 4];
            converted
                .extend_from_slice(point.encode_utf8(&mut storage).as_bytes())
                .map_err(|error| memory(py, error))
        })?;
        converted.as_slice()
    };
    match json::decode_checked(py, input, control) {
        Err(json::DecodeFailure::Invalid(error)) => {
            // Only a failed parse needs encoding verification. Include up to
            // three trailing bytes from a split scalar in the next window.
            if matches!(codec, OutputCodec::Utf8(_)) {
                let mut offset = 0;
                while offset < data.len() {
                    let end = offset.saturating_add(WORK_BYTES).min(data.len());
                    match std::str::from_utf8(&data[offset..end]) {
                        Ok(_) => offset = end,
                        Err(failure) if failure.error_len().is_none() && end < data.len() => {
                            offset += failure.valid_up_to();
                        }
                        Err(failure) => {
                            let start = offset + failure.valid_up_to();
                            let end = failure.error_len().map_or(data.len(), |len| start + len);
                            let cause = errors::unicode_decode_error_checked(
                                py,
                                data,
                                codec,
                                start,
                                end,
                                b"invalid or incomplete byte sequence",
                                control,
                            )?;
                            return Err(invalid_json(py, cause)?);
                        }
                    }
                    control::checkpoint(py, control)?;
                }
            }
            Err(invalid_json(py, error)?)
        }
        Err(json::DecodeFailure::Python(error)) => Err(error),
        Ok(result) => Ok(result),
    }
}

/// Materialize one non-NULL field using its already prepared column plan.
/// All normal failures propagate before the caller commits a fetch position.
pub(crate) fn field<'py>(
    py: Python<'py>,
    data: &[u8],
    plan: Plan,
    types: &OutputTypes,
    scope: Option<&Arc<Scope>>,
) -> PyResult<Bound<'py, PyAny>> {
    field_checked(py, data, plan, types, scope, None)
}

#[inline(never)]
fn geometry_field<'py>(
    py: Python<'py>,
    data: &[u8],
    scope: Option<&Arc<Scope>>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyAny>> {
    let parsed = geometry::validate_mysql_field(py, data, control)?;
    geometry::Geometry::from_validated(py, parsed, data, scope, control)
}

#[inline(never)]
fn vector_field<'py>(
    py: Python<'py>,
    data: &[u8],
    types: &OutputTypes,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyAny>> {
    use sqlaero_core::result::vector;
    const CHUNK: usize = 32 * 1024;
    // Whole-field validation rejects partial words before reading any value.
    if !data.len().is_multiple_of(4) || data.len() <= CHUNK {
        vector::validate(data).map_err(|error| content(py, error))?;
    } else {
        for chunk in data.chunks(CHUNK) {
            vector::validate(chunk).map_err(|error| content(py, error))?;
            control::checkpoint(py, control)?;
        }
    }
    let numpy = types
        .numpy_vector()
        .ok_or_else(|| errors::internal_state(py, "VECTOR requires a prepared NumPy output API"))?;
    let raw = if control.is_some() {
        crate::py_util::bytes_bounded(py, data, control)?
    } else {
        bytes(py, data)?
    };
    let invoke = || numpy.frombuffer.bind(py).call1((raw, numpy.dtype.bind(py)));
    if control.is_some() {
        control::callback(py, control, invoke)
    } else {
        invoke()
    }
}

fn set_members<'py>(
    py: Python<'py>,
    count: usize,
    mut next: impl FnMut() -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    use crate::py_util::tuple_from_ready;
    let tuple = match count {
        1 => tuple_from_ready(py, [next()?]),
        2 => tuple_from_ready(py, [next()?, next()?]),
        3 => tuple_from_ready(py, [next()?, next()?, next()?]),
        4 => tuple_from_ready(py, [next()?, next()?, next()?, next()?]),
        _ => {
            let mut members = Vec::new();
            members
                .try_reserve_exact(count)
                .map_err(|_| errors::memory_error(py))?;
            for _ in 0..count {
                members.push(next()?.unbind());
            }
            tuple_from_ready_vec(py, members)
        }
    };
    tuple.map(Bound::into_any)
}

#[inline(never)]
fn set_value<'py>(
    py: Python<'py>,
    data: &[u8],
    codec: OutputCodec,
    strict: bool,
    scope: Option<&Arc<Scope>>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyAny>> {
    use crate::py_util::decode_unicode;

    if data.is_empty() {
        return Ok(PyTuple::empty(py).into_any());
    }
    // Stay below both checkpoint intervals. Bound temporary member storage
    // before decoding anything, even for malformed wire values.
    if data.len() < 65_536 && matches!(codec, OutputCodec::Utf8(_)) {
        let count = 1 + data.iter().filter(|&&byte| byte == b',').take(64).count();
        if count <= 64 {
            if data.is_ascii() {
                let mut parts = data.split(|&byte| byte == b',');
                return set_members(py, count, || {
                    decode_unicode(
                        py,
                        parts.next().unwrap_or_default(),
                        DirectUnicode::Ascii,
                        c"strict",
                    )
                    .map(Bound::into_any)
                });
            }
            if let Ok(text) = std::str::from_utf8(data) {
                let mut parts = text.split(',');
                return set_members(py, count, || {
                    let part = parts.next().unwrap_or_default();
                    if part.is_ascii() {
                        return decode_unicode(
                            py,
                            part.as_bytes(),
                            DirectUnicode::Ascii,
                            c"strict",
                        )
                        .map(Bound::into_any);
                    }
                    let mut buf = [0u32; 128];
                    let mut len = 0;
                    for ch in part.chars() {
                        if len == buf.len() {
                            return decode_unicode(
                                py,
                                part.as_bytes(),
                                DirectUnicode::Utf8,
                                c"strict",
                            )
                            .map(Bound::into_any);
                        }
                        buf[len] = u32::from(ch);
                        len += 1;
                    }
                    codepoints(py, &buf[..len]).map(Bound::into_any)
                });
            }
        }
    }
    let values = points_checked(py, data, codec, strict, scope, control)?;
    let mut members = Vec::new();
    let mut start = 0;
    for end in 0..=values.len() {
        if end != 0 && end.is_multiple_of(WORK_BYTES / size_of::<u32>()) {
            control::checkpoint(py, control)?;
        }
        if end == values.len() || values[end] == u32::from(b',') {
            members
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
            members.push(codepoints(py, &values[start..end])?.into_any().unbind());
            start = end + 1;
        }
    }
    Ok(tuple_from_ready_vec(py, members)?.into_any())
}

pub(crate) fn field_checked<'py>(
    py: Python<'py>,
    data: &[u8],
    plan: Plan,
    types: &OutputTypes,
    scope: Option<&Arc<Scope>>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyAny>> {
    if matches!(plan.kind, Kind::Text | Kind::Set | Kind::Json)
        && let OutputCodec::Unknown(id) = plan.text
    {
        return Err(unknown_collation(py, id));
    }
    match plan.kind {
        Kind::Integer { unsigned, bits } => {
            let value =
                decode::integer(data, unsigned, bits).map_err(|error| content(py, error))?;
            integer_object(py, value)
        }
        Kind::Float32 | Kind::Float64 => {
            let value = decode::float(data).map_err(|error| content(py, error))?;
            float_f64(py, value).map(Bound::into_any)
        }
        Kind::Year => {
            let year = decode::year(data).map_err(|error| content(py, error))?;
            int_u64(py, u64::from(year)).map(Bound::into_any)
        }
        Kind::Decimal { exact } => {
            decode::decimal(data).map_err(|error| content(py, error))?;
            if !exact {
                let value = decode::float(data).map_err(|error| content(py, error))?;
                return float_f64(py, value).map(Bound::into_any);
            }
            let value = text_checked(py, data, plan.text, true, scope, control)?;
            let convert = || types.decimal_type(py).call1((value,));
            if control.is_some() {
                control::callback(py, control, convert)
            } else {
                convert()
            }
        }
        Kind::Bytes => bytes(py, data),
        Kind::Geometry => geometry_field(py, data, scope, control),
        Kind::Vector => vector_field(py, data, types, control),
        Kind::Bit { width, integer } => {
            let value = decode::bit(data, width).map_err(|error| content(py, error))?;
            if !integer {
                return bytes(py, data);
            }
            int_u64(py, value).map(Bound::into_any)
        }
        Kind::Text => {
            text_checked(py, data, plan.text, plan.strict_text, scope, control).map(Bound::into_any)
        }
        Kind::Json => json_value(py, data, plan.text, scope, control),
        Kind::Set => set_value(py, data, plan.text, plan.strict_text, scope, control),
        Kind::Date { strict } => match decode::date(data) {
            Ok(value) => PyDate::new(py, value.year, value.month, value.day).map(Bound::into_any),
            Err(error) if strict => Err(content(py, error)),
            Err(_) => text_checked(py, data, plan.text, plan.strict_text, scope, control)
                .map(Bound::into_any),
        },
        Kind::Datetime { strict } => match decode::datetime(data) {
            Ok((date, clock)) => PyDateTime::new(
                py,
                date.year,
                date.month,
                date.day,
                clock.hour,
                clock.minute,
                clock.second,
                clock.microsecond,
                None,
            )
            .map(Bound::into_any),
            Err(error) if strict => Err(content(py, error)),
            Err(_) => text_checked(py, data, plan.text, plan.strict_text, scope, control)
                .map(Bound::into_any),
        },
        Kind::Time { duration } => {
            let value = decode::time(data).map_err(|error| content(py, error))?;
            time_value(py, value, duration)
        }
        Kind::Null => Err(content(
            py,
            ContentError("NULL column contains a non-NULL field"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::exceptions::PyMemoryError;
    use pyo3::types::PyDict;
    use sqlaero_core::result::decode::Options;

    #[test]
    fn decode_error_copy_preserves_checkpoint_exception_identity() -> PyResult<()> {
        use pyo3::exceptions::{PyKeyboardInterrupt, PyTimeoutError};
        use std::cell::Cell;

        struct Interrupt {
            calls: Cell<usize>,
            error: PyErr,
        }
        impl Checkpoint for Interrupt {
            fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
                self.calls.set(self.calls.get() + 1);
                if self.calls.get() == 3 {
                    return Err(self.error.clone_ref(py));
                }
                Ok(())
            }
        }
        Python::initialize();
        Python::attach(|py| {
            let data = vec![0xff; WORK_BYTES * 2];
            for error in [
                PyKeyboardInterrupt::new_err(()),
                PyTimeoutError::new_err(()),
                errors::memory_error(py),
            ] {
                let stop = Interrupt {
                    calls: Cell::new(0),
                    error,
                };
                let caught =
                    points_checked(py, &data, OutputCodec::utf8(), true, None, Some(&stop))
                        .expect_err("invalid UTF-8");
                assert!(caught.value(py).is(stop.error.value(py)));
                assert_eq!(stop.calls.get(), 3);
                for codec in [
                    OutputCodec::utf8(),
                    OutputCodec::ascii(),
                    OutputCodec::Utf8mb3,
                ] {
                    stop.calls.set(0);
                    let caught = json_value(py, &data, codec, None, Some(&stop))
                        .expect_err("JSON decode interrupted");
                    assert!(caught.value(py).is(stop.error.value(py)));
                    assert!(caught.cause(py).is_none());
                    assert_eq!(stop.calls.get(), 3);
                }
            }
            Ok(())
        })
    }

    #[test]
    fn default_rows_preserve_raw_special_fields_precision_and_error_domains() -> PyResult<()> {
        use sqlaero_core::result::value::FieldValue;
        Python::initialize();
        Python::attach(|py| {
            let types = OutputTypes::new(
                py.import("decimal")?
                    .getattr("Decimal")?
                    .cast_into()?
                    .unbind(),
            );
            let plan = |code| Plan::new(code, 0, 63, 0, Options::default());
            for code in [242, 255] {
                let raw = field(py, b"bad", plan(code), &types, None)?;
                assert_eq!(raw.extract::<&[u8]>()?, b"bad");
            }
            let float = field(py, b"1.000000001", plan(4), &types, None)?;
            assert_eq!(float.extract::<f64>()?, 1.000000001);
            for (code, native, expected) in [
                (13, FieldValue::Signed(1900), ClientErrorCode::DecodeContent),
                (
                    9,
                    FieldValue::Signed(1 << 23),
                    ClientErrorCode::DecodeContent,
                ),
                (1, FieldValue::Unsigned(0), ClientErrorCode::InternalState),
                (
                    4,
                    FieldValue::Float32(f32::INFINITY),
                    ClientErrorCode::DecodeContent,
                ),
                (
                    11,
                    FieldValue::Duration(839 * 3_600_000_000),
                    ClientErrorCode::DecodeContent,
                ),
            ] {
                let error = value(py, native, plan(code), &types, None).unwrap_err();
                assert_eq!(
                    error.value(py).getattr("code")?.extract::<u32>()?,
                    expected as u32
                );
            }
            Ok(())
        })
    }

    #[test]
    fn vector_owns_readonly_little_endian_bytes_and_propagates_oom() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let base = OutputTypes::new(
                py.import("decimal")?
                    .getattr("Decimal")?
                    .cast_into()?
                    .unbind(),
            );
            let types = base.with_numpy_vector(
                py,
                crate::errors::output_capability(py, crate::providers::load_numpy_vector(py))?,
            );
            let plan = Plan::new(
                242,
                0,
                63,
                0,
                Options {
                    decode_vector: true,
                    ..Options::default()
                },
            );
            let raw = [-0.0_f32, 1.25].map(f32::to_le_bytes);
            let globals = PyDict::new(py);
            globals.set_item(
                "v",
                field_checked(
                    py,
                    raw.as_flattened(),
                    plan,
                    &types,
                    None,
                    Some(&control::Control::unlimited()),
                )?,
            )?;
            globals.set_item("empty", field(py, &[], plan, &types, None)?)?;
            py.run(
                c"
import numpy as np
assert v.shape == (2,) and np.signbit(v[0]) and v[0] == 0 and v[1] == 1.25
assert empty.shape == (0,)
for a in (v, empty):
    assert type(a) is np.ndarray and a.dtype == np.dtype('<f4')
    assert type(a.base) is bytes and a.flags.writeable is False
    try:
        a.setflags(write=True)
    except ValueError:
        pass
    else:
        raise AssertionError('mutable vector')
",
                Some(&globals),
                None,
            )?;
            for invalid in [
                &[0_u8; 3][..],
                &f32::NAN.to_le_bytes(),
                &f32::INFINITY.to_le_bytes(),
                &f32::NEG_INFINITY.to_le_bytes(),
            ] {
                let error = field(py, invalid, plan, &types, None).unwrap_err();
                assert_eq!(
                    error.value(py).getattr("code")?.extract::<u32>()?,
                    ClientErrorCode::DecodeContent as u32
                );
            }
            let probe = crate::providers::AllocationProbe::new(py)?;
            let data = vec![0_u8; WORK_BYTES + 4];
            let budget = control::Control::unlimited();
            for control in [None, Some(&budget as &dyn Checkpoint)] {
                let (result, ignored) =
                    probe.run(0, || field_checked(py, &data, plan, &types, None, control))?;
                assert!(!ignored);
                assert!(result.unwrap_err().is_instance_of::<PyMemoryError>(py));
                let array = field_checked(py, &data, plan, &types, None, control)?;
                assert_eq!(array.len()?, data.len() / 4);
            }
            Ok(())
        })
    }
}
