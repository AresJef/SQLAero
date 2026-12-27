//! Single-pass JSON output using jiter's validated streaming interface.

use crate::control::{self, Checkpoint};
use crate::errors;
use crate::py_util::{bool_obj, dict_new, float_f64, int_from_magnitude, int_i64, list};
use jiter::{
    Jiter, JiterError, LinePosition, NumberAny, NumberInt, Peek,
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
    let mut parser = Jiter::new(data);
    let mut progress = Progress::new(|_work| check());
    let mut work = DecodeWork {
        data,
        until_check: SIGNAL_WORK,
        progress: &mut progress,
        check: &check,
    };
    let first = parser.peek_checked(work.progress);
    let peek = work.root_result(py, first, parser.current_index())?;
    let value = read_value(py, &mut parser, peek, 0, &mut work)?;
    let start = parser.current_index();
    let end = parser.finish_checked(work.progress);
    work.root_result(py, end, parser.current_index() - start)?;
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
    until_check: usize,
    progress: &'a mut Progress<F>,
    check: &'a C,
}

impl<F, C: Fn() -> PyResult<()>> DecodeWork<'_, F, C> {
    #[cold]
    fn syntax(&self, py: Python<'_>, error: JiterError) -> DecodeFailure {
        let message = error_position(self.data, error.index, self.check)
            .and_then(|position| {
                errors::message(py, format_args!("{} at {position}", error.error_type))
            })
            .and_then(|message| PyString::from_bytes(py, message.as_bytes()));
        match message.and_then(|text| py.get_type::<PyValueError>().call1((text,))) {
            Ok(value) => DecodeFailure::Invalid(PyErr::from_value(value)),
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

    fn root_result<T>(
        &self,
        py: Python<'_>,
        result: Result<T, CheckedError<PyErr>>,
        skipped: usize,
    ) -> Result<T, DecodeFailure> {
        // A signal can become pending just after the last full root window.
        // Never poll again after a caller interruption or allocation failure.
        if skipped >= WORK_WINDOW && matches!(result, Ok(_) | Err(CheckedError::Json(_))) {
            (self.check)()?;
        }
        result.map_err(|error| self.checked_error(py, error))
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

fn read_value<'py, F, C>(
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
            let mut next = parser
                .known_array_checked(work.progress)
                .map_err(|error| work.checked_error(py, error))?;
            while let Some(item) = next {
                work.node()?;
                result.append(read_value(py, parser, item, depth + 1, work)?)?;
                next = parser
                    .array_step_checked(work.progress)
                    .map_err(|error| work.checked_error(py, error))?;
            }
            Ok(result.into_any())
        }
        Peek::Object => {
            check_depth(py, depth)?;
            let result = dict_new(py)?;
            let mut next = match parser.known_object_checked(work.progress) {
                Ok(key) => key.map(|key| string(py, key, work.progress)).transpose()?,
                Err(error) => return Err(work.checked_error(py, error)),
            };
            while let Some(key) = next {
                work.node()?;
                let item = parser
                    .peek_checked(work.progress)
                    .map_err(|error| work.checked_error(py, error))?;
                result.set_item(key, read_value(py, parser, item, depth + 1, work)?)?;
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
            NumberAny::Float(value) if !value.is_finite() => Err(DecodeFailure::Invalid(
                value_error(py, "JSON number is outside the finite binary64 range")?,
            )),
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

fn value_error(py: Python<'_>, message: &str) -> PyResult<PyErr> {
    let message = PyString::from_bytes(py, message.as_bytes())?;
    Ok(PyErr::from_value(
        py.get_type::<PyValueError>().call1((message,))?,
    ))
}

fn check_depth(py: Python<'_>, depth: usize) -> Result<(), DecodeFailure> {
    if depth >= MAX_DEPTH {
        return Err(DecodeFailure::Invalid(value_error(
            py,
            "JSON container recursion limit exceeded",
        )?));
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
    fn invalid_key_byte_precedes_the_whitespace_checkpoint() {
        Python::initialize();
        Python::attach(|py| {
            for (byte, message, offset) in [
                (0xff, "invalid unicode code point", 2),
                (0xc3, "invalid unicode code point", 2),
                (
                    0x01,
                    r"control character (\u0000-\u001F) found while parsing a string",
                    1,
                ),
            ] {
                for prefix in [b"{\"".as_slice(), b"{\"a\":0,\""] {
                    let mut data = prefix.to_vec();
                    data.extend_from_slice(&[byte, b'"']);
                    data.resize(data.len() + WORK_WINDOW, b' ');
                    data.extend_from_slice(b":1}");
                    let check = Windows::new(1);
                    let Err(DecodeFailure::Invalid(error)) =
                        decode_checked(py, &data, Some(&check))
                    else {
                        panic!("invalid key bytes must fail before scanning the colon");
                    };
                    assert_eq!(check.checked.get(), 0);
                    let expected = format!("{message} at line 1 column {}", prefix.len() + offset);
                    assert_eq!(error.value(py).str().unwrap().to_str().unwrap(), expected);
                }
            }
        });
    }

    #[test]
    fn colon_whitespace_stops_at_the_shared_window_boundary() {
        let mut data = br#"{"k""#.to_vec();
        let start = data.len();
        data.resize(start + 2 * WORK_WINDOW, b' ');
        data.extend_from_slice(b":1}");
        let mut parser = Jiter::new(&data);
        let mut progress = Progress::new(Err);
        assert!(matches!(
            parser.known_object_checked(&mut progress),
            Err(CheckedError::Interrupted(WORK_WINDOW))
        ));
        // The one-byte key already consumed one byte of the first window.
        assert_eq!(parser.current_index(), start + WORK_WINDOW - 1);
    }

    #[test]
    fn nested_whitespace_checks_every_separator() {
        Python::initialize();
        Python::attach(|py| {
            for (prefix, suffix) in [
                ("[", "0]"),
                ("[0", "]"),
                ("[0,", "1]"),
                ("[{", "\"a\":0}]"),
                ("[{\"a\"", ":0}]"),
                ("[{\"a\":", "0}]"),
                ("[{\"a\":0", "}]"),
                ("[{\"a\":0,", "\"b\":1}]"),
                ("[{\"a\":0,\"b\"", ":1}]"),
            ] {
                let mut data = prefix.as_bytes().to_vec();
                data.resize(data.len() + WORK_WINDOW, b' ');
                data.extend_from_slice(suffix.as_bytes());
                let check = Windows::new(1);
                assert!(
                    matches!(decode_checked(py, &data, Some(&check)),
                    Err(DecodeFailure::Python(error)) if error.is_instance_of::<PyKeyboardInterrupt>(py)),
                    "{prefix}"
                );
                assert_eq!(check.checked.get(), 1);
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
