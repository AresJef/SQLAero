//! Single-pass JSON output using jiter's validated streaming interface.

use crate::control::{self, Checkpoint};
use crate::errors;
use crate::py_util::{bool_obj, dict_new, float_f64, int_from_magnitude, int_i64, list};
use jiter::{
    Jiter, JiterError, JsonError, JsonErrorType, LinePosition, NumberAny, NumberInt, Peek,
    progress::{CheckedError, Progress, WORK_WINDOW},
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyString;

// Keep the fixed jiter Python parser's container recursion bound. Its number
// decoder also retains the upstream 4,300-digit resource bound.
const MAX_DEPTH: usize = 200;
// Share a work counter across nested containers. Resetting it per container
// would let many short nested arrays defer interruption for an entire field.
const SIGNAL_WORK: usize = 4096;

/// Preserve the origin of a failure instead of classifying user exceptions by
/// their Python class. A signal handler may itself raise ValueError.
pub(crate) enum DecodeFailure {
    Invalid(PyErr),
    Python(PyErr),
}

impl From<PyErr> for DecodeFailure {
    fn from(error: PyErr) -> Self {
        Self::Python(error)
    }
}

impl DecodeFailure {
    pub(crate) fn into_python(self) -> PyErr {
        match self {
            Self::Invalid(error) | Self::Python(error) => error,
        }
    }
}

/// Decode one complete JSON document directly into its final Python objects.
///
/// The public streaming API lets us reject finite text that overflows f64
/// before constructing a Python float. PythonParse has no such callback; a
/// second validation pass or a temporary generic value tree is unnecessary.
pub(crate) fn decode<'py>(
    py: Python<'py>,
    data: &[u8],
) -> Result<Bound<'py, PyAny>, DecodeFailure> {
    decode_with(py, data, || py.check_signals())
}

pub(crate) fn decode_checked<'py>(
    py: Python<'py>,
    data: &[u8],
    control: Option<&dyn Checkpoint>,
) -> Result<Bound<'py, PyAny>, DecodeFailure> {
    match control {
        Some(control) => decode_with(py, data, || control::check(py, control)),
        None => decode(py, data),
    }
}

fn decode_with<'py>(
    py: Python<'py>,
    data: &[u8],
    check: impl Fn() -> PyResult<()>,
) -> Result<Bound<'py, PyAny>, DecodeFailure> {
    if data.len() < WORK_WINDOW {
        decode_document::<false, _>(py, data, check)
    } else {
        decode_document::<true, _>(py, data, check)
    }
}

fn decode_document<'py, const PREFLIGHT: bool, C: Fn() -> PyResult<()>>(
    py: Python<'py>,
    data: &[u8],
    check: C,
) -> Result<Bound<'py, PyAny>, DecodeFailure> {
    let input = if PREFLIGHT {
        root_whitespace(data, &check)?
    } else {
        data
    };
    let leading = data.len() - input.len();
    let mut parser = Jiter::new(input);
    let mut progress = Progress::new(|_work| check());
    let mut work = DecodeWork {
        data,
        leading,
        until_check: SIGNAL_WORK,
        progress: &mut progress,
        check: &check,
    };
    let peek = parser.peek().map_err(|error| work.syntax(py, error))?;
    let value = read_value::<PREFLIGHT, _, _>(py, &mut parser, peek, 0, &mut work)?;
    let tail = root_whitespace(&input[parser.current_index()..], &check)?;
    if !tail.is_empty() {
        return Err(work.syntax(
            py,
            JsonError {
                error_type: JsonErrorType::TrailingCharacters,
                index: input.len() - tail.len(),
            }
            .into(),
        ));
    }
    Ok(value)
}

/// Match jiter's byte-based coordinates, including its distinct EOF column
/// and the line advance before reporting an index on the newline itself.
fn error_position(
    data: &[u8],
    index: usize,
    check: &impl Fn() -> PyResult<()>,
) -> PyResult<LinePosition> {
    let end = index.saturating_add(1).min(data.len());
    let mut line = 1;
    let mut last_line_start = 0;
    for (window, chunk) in data[..end].chunks(WORK_WINDOW).enumerate() {
        for (offset, &byte) in chunk.iter().enumerate() {
            if byte == b'\n' {
                line += 1;
                last_line_start = window * WORK_WINDOW + offset + 1;
            }
        }
        if chunk.len() == WORK_WINDOW {
            check()?;
        }
    }
    Ok(LinePosition::new(line, end - last_line_start))
}

struct DecodeWork<'a, F, C> {
    data: &'a [u8],
    leading: usize,
    until_check: usize,
    progress: &'a mut Progress<F>,
    check: &'a C,
}

impl<F, C: Fn() -> PyResult<()>> DecodeWork<'_, F, C> {
    #[cold]
    fn syntax(&self, py: Python<'_>, error: JiterError) -> DecodeFailure {
        let message = error_position(
            self.data,
            self.leading.saturating_add(error.index),
            self.check,
        )
        .and_then(|position| {
            errors::message(py, format_args!("{} at {position}", error.error_type))
        })
        .and_then(|message| PyString::from_bytes(py, message.as_bytes()));
        match message {
            Ok(message) => DecodeFailure::Invalid(PyErr::from_type(
                py.get_type::<PyValueError>(),
                message.unbind(),
            )),
            Err(error) => DecodeFailure::Python(error),
        }
    }

    fn checked_error(&self, py: Python<'_>, error: CheckedError<PyErr>) -> DecodeFailure {
        match error {
            CheckedError::Json(error) => self.syntax(py, error),
            CheckedError::Interrupted(error) => DecodeFailure::Python(error),
            CheckedError::Allocation(_) => DecodeFailure::Python(errors::memory_error(py)),
        }
    }

    /// Look ahead only through whitespace the next container call may skip.
    /// Jiter still consumes that whitespace and validates the original tokens.
    #[inline]
    fn preflight<const PREFLIGHT: bool>(
        &self,
        start: usize,
        comma: bool,
        key: bool,
    ) -> PyResult<()> {
        let start = self.leading + start;
        if !PREFLIGHT || self.data.len().saturating_sub(start) < WORK_WINDOW {
            return Ok(());
        }
        let mut rest = whitespace(&self.data[start..], self.check)?;
        if comma {
            let Some((b',', tail)) = rest.split_first() else {
                return Ok(());
            };
            rest = whitespace(tail, self.check)?;
        }
        if key && let Some((b'"', tail)) = rest.split_first() {
            // The checked key API also skips the whitespace before its colon.
            // Locate the closing quote without decoding or allocating a key.
            let mut offset = 0;
            for (index, chunk) in tail.chunks(WORK_WINDOW).enumerate() {
                let end = index * WORK_WINDOW + chunk.len();
                while offset < end {
                    match tail[offset] {
                        0..=31 => return Ok(()),
                        b'\\' => {
                            let Some(len) = key_escape_len(&tail[offset..]) else {
                                return Ok(());
                            };
                            // An escape can end inside the next window. Keep the
                            // cursor there while still checking this boundary.
                            offset += len;
                        }
                        b'"' => {
                            let after_quote = offset + 1;
                            if after_quote.is_multiple_of(WORK_WINDOW) {
                                (self.check)()?;
                            }
                            whitespace(&tail[after_quote..], self.check)?;
                            return Ok(());
                        }
                        _ => offset += 1,
                    }
                }
                if chunk.len() == WORK_WINDOW {
                    (self.check)()?;
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn node(&mut self) -> PyResult<()> {
        self.until_check -= 1;
        if self.until_check == 0 {
            self.until_check = SIGNAL_WORK;
            (self.check)()?;
        }
        Ok(())
    }
}

fn key_escape_len(data: &[u8]) -> Option<usize> {
    match data {
        [
            b'\\',
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't',
            ..,
        ] => Some(2),
        [b'\\', b'u', ..] => match unicode_escape(data)? {
            0xDC00..=0xDFFF => None,
            0xD800..=0xDBFF => match unicode_escape(&data[6..])? {
                0xDC00..=0xDFFF => Some(12),
                _ => None,
            },
            _ => Some(6),
        },
        _ => None,
    }
}

fn unicode_escape(data: &[u8]) -> Option<u16> {
    let [b'\\', b'u', digits @ ..] = data else {
        return None;
    };
    digits.get(..4)?.iter().try_fold(0, |value, &digit| {
        let digit = char::from(digit).to_digit(16)? as u16;
        Some(value << 4 | digit)
    })
}

/// Consume root whitespace without feeding the scanned prefix back to jiter.
fn root_whitespace<'a>(data: &'a [u8], check: &impl Fn() -> PyResult<()>) -> PyResult<&'a [u8]> {
    let rest = whitespace(data, check)?;
    if data.len() - rest.len() >= WORK_WINDOW {
        // A signal can become pending just after the last full-window check.
        check()?;
    }
    Ok(rest)
}

fn whitespace<'a>(data: &'a [u8], check: &impl Fn() -> PyResult<()>) -> PyResult<&'a [u8]> {
    for (index, chunk) in data.chunks(WORK_WINDOW).enumerate() {
        if let Some(offset) = chunk
            .iter()
            .position(|byte| !matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
        {
            return Ok(&data[index * WORK_WINDOW + offset..]);
        }
        if chunk.len() == WORK_WINDOW {
            check()?;
        }
    }
    Ok(&[])
}

/// Bound conversion and copying work as well as JSON token decoding.
///
/// The unpublished Unicode object is uniquely owned until every character is
/// initialized. No hashing, UTF-8 access or reference cloning may occur before
/// completion. Signal handlers cannot discover this untracked, private object;
/// failure drops its sole owner without publishing a partly initialized value.
/// This relies on private ownership, not the GIL: Unicode is not GC-tracked,
/// progress callbacks receive no reference to the object, and no shared cache
/// stores it. These are the public PyUnicode_New initialization requirements.
fn string<'py, F>(
    py: Python<'py>,
    text: &str,
    progress: &mut Progress<F>,
) -> PyResult<Bound<'py, PyString>>
where
    F: FnMut(usize) -> PyResult<()>,
{
    if text.len() <= WORK_WINDOW {
        return PyString::from_bytes(py, text.as_bytes());
    }
    let mut count = 0;
    let mut maxchar = 0x7f;
    let mut start = 0;
    while start < text.len() {
        let mut end = start.saturating_add(WORK_WINDOW).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let chunk = &text[start..end];
        if chunk.is_ascii() {
            count += chunk.len();
        } else {
            count += chunk.chars().count();
            // The parser already validated UTF-8. Lead-byte classes select
            // sufficient Unicode storage without decoding each scalar twice.
            // Continuation bytes are below every lead-byte threshold here.
            let largest = chunk.bytes().max().unwrap_or_default();
            let required = if largest >= 0xf0 {
                0x10ffff
            } else if largest >= 0xc4 {
                0xffff
            } else {
                0xff
            };
            maxchar = maxchar.max(required);
        }
        progress.checkpoint(end - start)?;
        start = end;
    }
    // SAFETY: count is no greater than the owned input's byte length, which
    // fits Py_ssize_t. The measured maxchar selects a sufficient public Unicode
    // storage kind. From-owned conversion does not increment its reference.
    let value = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyUnicode_New(count as isize, maxchar),
        )?
    };
    // SAFETY: value is a new, unique Unicode object from the public constructor.
    // Keep its owner alive; never expose its buffer outside this function.
    let (kind, output) = unsafe {
        (
            pyo3::ffi::PyUnicode_KIND(value.as_ptr()),
            pyo3::ffi::PyUnicode_DATA(value.as_ptr()),
        )
    };
    let mut start = 0;
    let mut position = 0;
    while start < text.len() {
        let mut end = start.saturating_add(WORK_WINDOW).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let chunk = &text[start..end];
        if maxchar <= 0x7f {
            // SAFETY: ASCII has one byte per character, output is kind 1, the
            // ranges are independent and the measured allocation covers them.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    chunk.as_ptr(),
                    output.cast::<u8>().add(position),
                    chunk.len(),
                );
            }
            position += chunk.len();
        } else {
            for point in chunk.chars() {
                // SAFETY: each scalar fits the measured kind and position is
                // below count. No borrowed reference survives a signal check.
                unsafe {
                    match kind {
                        pyo3::ffi::PyUnicode_1BYTE_KIND => {
                            output.cast::<u8>().add(position).write(point as u8)
                        }
                        pyo3::ffi::PyUnicode_2BYTE_KIND => {
                            output.cast::<u16>().add(position).write(point as u16)
                        }
                        _ => output.cast::<u32>().add(position).write(u32::from(point)),
                    }
                }
                position += 1;
            }
        }
        progress.checkpoint(end - start)?;
        start = end;
    }
    value.cast_into::<PyString>().map_err(Into::into)
}

fn read_value<'py, const PREFLIGHT: bool, F, C>(
    py: Python<'py>,
    parser: &mut Jiter<'_>,
    peek: Peek,
    depth: usize,
    work: &mut DecodeWork<'_, F, C>,
) -> Result<Bound<'py, PyAny>, DecodeFailure>
where
    F: FnMut(usize) -> PyResult<()>,
    C: Fn() -> PyResult<()>,
{
    match peek {
        Peek::Null => {
            parser
                .known_null()
                .map_err(|error| work.syntax(py, error))?;
            Ok(py.None().into_bound(py))
        }
        Peek::True | Peek::False => {
            let value = parser
                .known_bool(peek)
                .map_err(|error| work.syntax(py, error))?;
            Ok(bool_obj(py, value)?.into_any())
        }
        Peek::String => {
            let text = match parser.known_str_checked(work.progress) {
                Ok(text) => text,
                Err(error) => return Err(work.checked_error(py, error)),
            };
            Ok(string(py, text, work.progress)?.into_any())
        }
        Peek::Array => {
            check_depth(py, depth)?;
            let result = list(py, [])?;
            work.preflight::<PREFLIGHT>(parser.current_index() + 1, false, false)?;
            let mut next = parser
                .known_array()
                .map_err(|error| work.syntax(py, error))?;
            while let Some(item) = next {
                work.node()?;
                result.append(read_value::<PREFLIGHT, _, _>(
                    py,
                    parser,
                    item,
                    depth + 1,
                    work,
                )?)?;
                work.preflight::<PREFLIGHT>(parser.current_index(), true, false)?;
                next = parser
                    .array_step()
                    .map_err(|error| work.syntax(py, error))?;
            }
            Ok(result.into_any())
        }
        Peek::Object => {
            check_depth(py, depth)?;
            let result = dict_new(py)?;
            work.preflight::<PREFLIGHT>(parser.current_index() + 1, false, true)?;
            let mut next = match parser.known_object_checked(work.progress) {
                Ok(key) => key.map(|key| string(py, key, work.progress)).transpose()?,
                Err(error) => return Err(work.checked_error(py, error)),
            };
            while let Some(key) = next {
                work.node()?;
                work.preflight::<PREFLIGHT>(parser.current_index(), false, false)?;
                let item = parser.peek().map_err(|error| work.syntax(py, error))?;
                result.set_item(
                    key,
                    read_value::<PREFLIGHT, _, _>(py, parser, item, depth + 1, work)?,
                )?;
                work.preflight::<PREFLIGHT>(parser.current_index(), true, true)?;
                next = match parser.next_key_checked(work.progress) {
                    Ok(key) => key.map(|key| string(py, key, work.progress)).transpose()?,
                    Err(error) => return Err(work.checked_error(py, error)),
                };
            }
            Ok(result.into_any())
        }
        _ => match parser
            .known_number(peek)
            .map_err(|error| work.syntax(py, error))?
        {
            NumberAny::Float(value) if !value.is_finite() => {
                Err(DecodeFailure::Invalid(crate::errors::builtin_message::<
                    PyValueError,
                >(
                    py,
                    "JSON number is outside the finite binary64 range",
                )))
            }
            NumberAny::Float(value) => Ok(float_f64(py, value)?.into_any()),
            NumberAny::Int(NumberInt::Int(value)) => Ok(int_i64(py, value)?.into_any()),
            NumberAny::Int(NumberInt::BigInt(value)) => Ok(int_from_magnitude(
                py,
                value.sign() == num_bigint::Sign::Minus,
                value.iter_u32_digits(),
            )?
            .into_any()),
        },
    }
}

fn check_depth(py: Python<'_>, depth: usize) -> Result<(), DecodeFailure> {
    if depth >= MAX_DEPTH {
        return Err(DecodeFailure::Invalid(crate::errors::builtin_message::<
            PyValueError,
        >(
            py,
            "JSON container recursion limit exceeded",
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::exceptions::PyKeyboardInterrupt;
    use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    struct Windows {
        checked: Cell<usize>,
        interrupt_at: usize,
    }

    impl Windows {
        fn new(interrupt_at: usize) -> Self {
            Self {
                checked: Cell::new(0),
                interrupt_at,
            }
        }
    }

    impl Checkpoint for Windows {
        fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
            let count = self.checked.get() + 1;
            self.checked.set(count);
            if count == self.interrupt_at {
                return Err(errors::builtin_message::<PyKeyboardInterrupt>(
                    py,
                    "interrupted at the JSON work boundary",
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn four_mib_root_whitespace_checks_the_last_boundary_in_both_directions() {
        Python::initialize();
        Python::attach(|py| {
            for token in [0, 64 * WORK_WINDOW] {
                let mut data = vec![b' '; 64 * WORK_WINDOW + 1];
                data[token] = b'1';
                let check = Windows::new(usize::MAX);
                let value = decode_checked(py, &data, Some(&check))
                    .map_err(DecodeFailure::into_python)
                    .unwrap();
                assert_eq!(value.extract::<u8>().unwrap(), 1);
                assert_eq!(check.checked.get(), 65);

                // Work can become interrupted just after the 64th window.
                let check = Windows::new(65);
                let result = decode_checked(py, &data, Some(&check));
                assert!(matches!(result, Err(DecodeFailure::Python(error))
                    if error.is_instance_of::<PyKeyboardInterrupt>(py)));
                assert_eq!(check.checked.get(), 65);

                let expired = IoBudget::starting_at(
                    Instant::now() - Duration::from_secs(2),
                    TimeoutKind::Operation,
                    Some(Duration::from_secs(1)),
                    None,
                    None,
                );
                let result = decode_checked(py, &data, Some(&expired));
                assert!(matches!(result, Err(DecodeFailure::Python(error))
                    if error.is_instance_of::<errors::OperationalTimeoutError>(py)));
            }
        });
    }

    #[test]
    fn invalid_key_escape_precedes_an_unreached_checkpoint() {
        Python::initialize();
        Python::attach(|py| {
            for (escape, column) in [(br"\q".as_slice(), 4), (br"\u12q4".as_slice(), 7)] {
                let mut data = b"{\"".to_vec();
                data.extend_from_slice(escape);
                data.resize(data.len() + WORK_WINDOW, b' ');
                data.extend_from_slice(b"\":1}");
                let check = Windows::new(1);
                let Err(DecodeFailure::Invalid(error)) = decode_checked(py, &data, Some(&check))
                else {
                    panic!("the malformed key must retain its syntax error");
                };
                let expected = format!("invalid escape at line 1 column {column}");
                assert_eq!(error.value(py).str().unwrap().to_str().unwrap(), expected);
                assert_eq!(check.checked.get(), 0);
            }
        });
    }

    #[test]
    fn invalid_key_surrogates_precede_the_whitespace_checkpoint() {
        Python::initialize();
        Python::attach(|py| {
            for (escape, message, column) in [
                (br"\uD800".as_slice(), "unexpected end of hex escape", 9),
                (br"\uDC00", "lone leading surrogate in hex escape", 8),
                (br"\uDC00\uD800", "lone leading surrogate in hex escape", 8),
                (br"\uD800\n", "unexpected end of hex escape", 10),
                (br"\uD800\u0041", "lone leading surrogate in hex escape", 14),
                (br"\uD800\uDEq0", "invalid escape", 13),
            ] {
                let mut data = b"{\"".to_vec();
                data.extend_from_slice(escape);
                data.push(b'"');
                data.resize(data.len() + WORK_WINDOW, b' ');
                data.extend_from_slice(b":1}");
                let check = Windows::new(1);
                let Err(DecodeFailure::Invalid(error)) = decode_checked(py, &data, Some(&check))
                else {
                    panic!("the malformed surrogate must retain its syntax error");
                };
                let expected = format!("{message} at line 1 column {column}");
                assert_eq!(error.value(py).str().unwrap().to_str().unwrap(), expected);
                assert_eq!(check.checked.get(), 0);
            }
        });
    }

    #[test]
    fn a_key_surrogate_pair_crossing_a_work_window_keeps_the_checkpoint() {
        Python::initialize();
        Python::attach(|py| {
            let mut data = b"{\"".to_vec();
            data.resize(2 + WORK_WINDOW - 6, b'a');
            data.extend_from_slice(br#"\uD83D\uDE00":1}"#);
            let check = Windows::new(1);
            assert!(matches!(decode_checked(py, &data, Some(&check)),
                Err(DecodeFailure::Python(error)) if error.is_instance_of::<PyKeyboardInterrupt>(py)));
            assert_eq!(check.checked.get(), 1);
        });
    }

    #[test]
    fn error_position_matches_jiter_at_byte_newline_and_eof_boundaries() {
        let mut data = vec![b' '; 2 * WORK_WINDOW + 3];
        data[WORK_WINDOW - 1] = b'\n';
        data[WORK_WINDOW..WORK_WINDOW + 2].copy_from_slice("é".as_bytes());
        *data.last_mut().unwrap() = b'\n';
        for input in [&data[..], &data[..0]] {
            for index in [
                0,
                WORK_WINDOW - 2,
                WORK_WINDOW - 1,
                WORK_WINDOW,
                WORK_WINDOW + 1,
                input.len().saturating_sub(1),
                input.len(),
                input.len() + 1,
            ] {
                let checked = Cell::new(0);
                let position = error_position(input, index, &|| {
                    checked.set(checked.get() + 1);
                    Ok(())
                })
                .unwrap();
                assert_eq!(position, LinePosition::find(input, index));
                assert_eq!(checked.get(), (index + 1).min(input.len()) / WORK_WINDOW);
            }
        }
    }

    #[test]
    fn trailing_error_position_checks_for_interruption() {
        Python::initialize();
        Python::attach(|py| {
            let mut data = vec![b' '; WORK_WINDOW + 2];
            data[0] = b'1';
            data[WORK_WINDOW + 1] = b']';
            let check = Windows::new(3);
            let result = decode_checked(py, &data, Some(&check));
            assert!(matches!(result, Err(DecodeFailure::Python(error))
                if error.is_instance_of::<PyKeyboardInterrupt>(py)));
            assert_eq!(check.checked.get(), 3);
        });
    }
}
