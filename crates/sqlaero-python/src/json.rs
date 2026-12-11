//! Single-pass JSON output using jiter's validated streaming interface.

use crate::control::{self, Checkpoint};
use crate::errors;
use crate::py_util::{bool_obj, dict_new, float_f64, int_from_magnitude, int_i64};
use jiter::{
    Jiter, NumberAny, NumberInt, Peek,
    progress::{CheckedError, Progress, WORK_WINDOW},
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString};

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
    decode_checked(py, data, None)
}

pub(crate) fn decode_checked<'py>(
    py: Python<'py>,
    data: &[u8],
    control: Option<&dyn Checkpoint>,
) -> Result<Bound<'py, PyAny>, DecodeFailure> {
    if data.len() < WORK_WINDOW {
        decode_document::<false>(py, data, control)
    } else {
        decode_document::<true>(py, data, control)
    }
}

fn decode_document<'py, const PREFLIGHT: bool>(
    py: Python<'py>,
    data: &[u8],
    control: Option<&dyn Checkpoint>,
) -> Result<Bound<'py, PyAny>, DecodeFailure> {
    let mut parser = Jiter::new(data);
    let check = || control::checkpoint(py, control);
    let mut progress = Progress::new(|_work| check());
    let mut work = DecodeWork {
        data,
        until_check: SIGNAL_WORK,
        progress: &mut progress,
        check: &check,
    };
    work.preflight::<PREFLIGHT>(0, false, false)?;
    let peek = parser.peek().map_err(|error| syntax(py, &parser, error))?;
    let value = read_value::<PREFLIGHT, _, _>(py, &mut parser, peek, 0, &mut work)?;
    work.preflight::<PREFLIGHT>(parser.current_index(), false, false)?;
    parser
        .finish()
        .map_err(|error| syntax(py, &parser, error))?;
    Ok(value)
}

fn syntax(py: Python<'_>, parser: &Jiter<'_>, error: jiter::JiterError) -> DecodeFailure {
    let position = error.get_position(parser);
    let message = errors::message(py, format_args!("{} at {position}", error.error_type))
        .and_then(|message| PyString::from_bytes(py, message.as_bytes()));
    match message {
        Ok(message) => DecodeFailure::Invalid(PyErr::from_type(
            py.get_type::<PyValueError>(),
            message.unbind(),
        )),
        Err(error) => DecodeFailure::Python(error),
    }
}

struct DecodeWork<'a, F, C> {
    data: &'a [u8],
    until_check: usize,
    progress: &'a mut Progress<F>,
    check: &'a C,
}

impl<F, C: Fn() -> PyResult<()>> DecodeWork<'_, F, C> {
    /// Look only at whitespace the next parser call may skip. Jiter still
    /// consumes the original input and reports all syntax errors and positions.
    #[inline]
    fn preflight<const PREFLIGHT: bool>(
        &self,
        start: usize,
        comma: bool,
        key: bool,
    ) -> PyResult<()> {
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
            let mut escaped = false;
            for (index, chunk) in tail.chunks(WORK_WINDOW).enumerate() {
                for (offset, &byte) in chunk.iter().enumerate() {
                    if byte < b' ' {
                        return Ok(());
                    }
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        whitespace(&tail[index * WORK_WINDOW + offset + 1..], self.check)?;
                        return Ok(());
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

fn checked_error(py: Python<'_>, parser: &Jiter<'_>, error: CheckedError<PyErr>) -> DecodeFailure {
    match error {
        CheckedError::Json(error) => syntax(py, parser, error),
        CheckedError::Interrupted(error) => DecodeFailure::Python(error),
        CheckedError::Allocation(_) => DecodeFailure::Python(errors::memory_error(py)),
    }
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
                .map_err(|error| syntax(py, parser, error))?;
            Ok(py.None().into_bound(py))
        }
        Peek::True | Peek::False => {
            let value = parser
                .known_bool(peek)
                .map_err(|error| syntax(py, parser, error))?;
            Ok(bool_obj(py, value)?.into_any())
        }
        Peek::String => {
            let text = match parser.known_str_checked(work.progress) {
                Ok(text) => text,
                Err(error) => return Err(checked_error(py, parser, error)),
            };
            Ok(string(py, text, work.progress)?.into_any())
        }
        Peek::Array => {
            check_depth(py, depth)?;
            // SAFETY: the public constructor returns a new exact list or NULL.
            // Keep allocation failure as the original MemoryError, not a panic.
            let result = unsafe {
                Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyList_New(0))?
                    .cast_into_unchecked::<PyList>()
            };
            work.preflight::<PREFLIGHT>(parser.current_index() + 1, false, false)?;
            let mut next = parser
                .known_array()
                .map_err(|error| syntax(py, parser, error))?;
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
                    .map_err(|error| syntax(py, parser, error))?;
            }
            Ok(result.into_any())
        }
        Peek::Object => {
            check_depth(py, depth)?;
            let result = dict_new(py)?;
            work.preflight::<PREFLIGHT>(parser.current_index() + 1, false, true)?;
            let mut next = match parser.known_object_checked(work.progress) {
                Ok(key) => key.map(|key| string(py, key, work.progress)).transpose()?,
                Err(error) => return Err(checked_error(py, parser, error)),
            };
            while let Some(key) = next {
                work.node()?;
                work.preflight::<PREFLIGHT>(parser.current_index(), false, false)?;
                let item = parser.peek().map_err(|error| syntax(py, parser, error))?;
                result.set_item(
                    key,
                    read_value::<PREFLIGHT, _, _>(py, parser, item, depth + 1, work)?,
                )?;
                work.preflight::<PREFLIGHT>(parser.current_index(), true, true)?;
                next = match parser.next_key_checked(work.progress) {
                    Ok(key) => key.map(|key| string(py, key, work.progress)).transpose()?,
                    Err(error) => return Err(checked_error(py, parser, error)),
                };
            }
            Ok(result.into_any())
        }
        _ => match parser
            .known_number(peek)
            .map_err(|error| syntax(py, parser, error))?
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
