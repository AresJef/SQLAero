//! Bounded, base-storage Unicode reading shared by native output targets.

use crate::control::Checkpoint;
use crate::control::WORK_BYTES;
use crate::control::checkpoint;
use crate::errors;
use crate::py_util::python_index;
use pyo3::exceptions::PyUnicodeEncodeError;
use pyo3::prelude::*;
use pyo3::types::{PyString, PyStringData, PyStringMethods};
use sqlaero_transcode::utf8::{self, EncodeError};
use sqlaero_transcode::value::{Consumer, ScalarRef};

const CHARACTERS: usize = WORK_BYTES / 4;

unsafe extern "C" {
    fn sqlaero_unicode_window(
        source: *mut pyo3::ffi::PyObject,
        limit: isize,
        data: *mut *const std::ffi::c_char,
        checkpoint_length: *mut isize,
    ) -> isize;
    fn sqlaero_unicode_is_ascii(source: *mut pyo3::ffi::PyObject) -> std::ffi::c_int;
}

pub(crate) const SHORT_UCS4_BYTES: usize = 64;

/// Locate the last occupied code point in a short, fixed-width source while
/// keeping any NUL inside the value.
pub(crate) fn short_ucs4_count(source: &[u8]) -> usize {
    let (points, tail) = source.as_chunks::<4>();
    if tail.is_empty() {
        return points
            .iter()
            .rposition(|point| *point != [0; 4])
            .map_or(0, |last| last + 1);
    }
    // Preserve the existing byte-level estimate for a partial last point.
    source
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |last| last / 4 + 1)
}

/// Encode a short native-endian source into its complete UTF-8 value. An
/// invalid point returns to the caller's existing source diagnostic.
pub(crate) fn short_ucs4_text<'a>(
    source: &[u8],
    output: &'a mut [u8; SHORT_UCS4_BYTES],
) -> Option<&'a str> {
    let (points, tail) = source.as_chunks::<4>();
    if !tail.is_empty() || source.len() > output.len() {
        return None;
    }
    let mut written = 0;
    for &word in points {
        let character = char::from_u32(u32::from_ne_bytes(word))?;
        // Capacity is at least four bytes per source point. Each encode
        // appends a complete, valid UTF-8 character to the initialized prefix.
        written += character.encode_utf8(&mut output[written..]).len();
    }
    // SAFETY: the returned prefix consists only of contiguous complete
    // sequences written by char::encode_utf8. It borrows the caller's stack.
    Some(unsafe { std::str::from_utf8_unchecked(&output[..written]) })
}

/// An owned native metadata snapshot through the same base-string reader as
/// ordinary values. No subclass conversion or whole long UTF-8 conversion.
pub(crate) fn snapshot(source: &Bound<'_, PyString>, budget: &dyn Checkpoint) -> PyResult<String> {
    let append = |output: &mut String, text: &str| append_fragment(source.py(), output, text);
    let mut output = String::new();
    read_write_text(
        source,
        &mut output,
        Some(budget),
        "utf-8",
        append,
        |output, part| append_part(source.py(), output, part),
    )?;
    Ok(output)
}

/// Append bounded UTF-8 windows with the complete surrogate-run diagnostic.
pub(crate) fn append_utf8(
    source: &Bound<'_, PyString>,
    output: &mut String,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    read_text(
        source,
        output,
        budget,
        "utf-8",
        |output, text| append_fragment(source.py(), output, text),
        |output, part| append_part(source.py(), output, part).map_err(TextFailure::Python),
        std::convert::identity,
    )
}

fn append_fragment(py: Python<'_>, output: &mut String, text: &str) -> PyResult<()> {
    sqlaero_transcode::buffer::append_text(output, text, usize::MAX)
        .map_err(|_| errors::memory_error(py))
}

fn append_part(py: Python<'_>, output: &mut String, part: TextPart<'_>) -> PyResult<()> {
    match part {
        TextPart::Fragment(_, text) => append_fragment(py, output, text),
        TextPart::Start | TextPart::End(_) => Ok(()),
    }
}

/// Source C-string admission, independent of target encoding or key policy.
/// Scan immutable actual str storage in bounded units without a UTF-8 copy.
pub(crate) fn contains_nul(
    source: &Bound<'_, PyString>,
    budget: &dyn Checkpoint,
) -> PyResult<bool> {
    let py = source.py();
    // SAFETY: the owning real str is immutable and live throughout this read,
    // under the same pinned GIL/NoGIL storage contract as write/same below.
    let data = unsafe { source.data()? };
    macro_rules! scan {
        ($values:expr) => {{
            for chunk in $values.chunks(crate::control::WORK_BYTES / 4) {
                crate::control::check(py, budget)?;
                if chunk.contains(&0) {
                    return Ok(true);
                }
            }
        }};
    }
    match data {
        PyStringData::Ucs1(values) => scan!(values),
        PyStringData::Ucs2(values) => scan!(values),
        PyStringData::Ucs4(values) => scan!(values),
    }
    Ok(false)
}

/// Compare complete immutable base names without Python equality, UTF-8
/// materialization or JSON key policy. Source schemas may contain surrogates;
/// only the target's actual name output decides whether they are admissible.
pub(crate) fn same(
    left: &Bound<'_, PyString>,
    right: &Bound<'_, PyString>,
    budget: &dyn Checkpoint,
) -> PyResult<bool> {
    if left.is(right) {
        return Ok(true);
    }
    let py = left.py();
    // SAFETY: both true str owners remain live. Their immutable base character
    // storage follows the same GIL/NoGIL acquisition contract as write below.
    let (left, right) = unsafe { (left.data()?, right.data()?) };
    let length = |value: &PyStringData<'_>| match value {
        PyStringData::Ucs1(values) => values.len(),
        PyStringData::Ucs2(values) => values.len(),
        PyStringData::Ucs4(values) => values.len(),
    };
    if length(&left) != length(&right) {
        return Ok(false);
    }
    let point = |value: &PyStringData<'_>, index: usize| match value {
        PyStringData::Ucs1(values) => u32::from(values[index]),
        PyStringData::Ucs2(values) => u32::from(values[index]),
        PyStringData::Ucs4(values) => values[index],
    };
    for start in (0..length(&left)).step_by(crate::control::WORK_BYTES / 4) {
        crate::control::check(py, budget)?;
        let end = (start + crate::control::WORK_BYTES / 4).min(length(&left));
        let equal = match (&left, &right) {
            (PyStringData::Ucs1(a), PyStringData::Ucs1(b)) => a[start..end] == b[start..end],
            (PyStringData::Ucs2(a), PyStringData::Ucs2(b)) => a[start..end] == b[start..end],
            (PyStringData::Ucs4(a), PyStringData::Ucs4(b)) => a[start..end] == b[start..end],
            _ => (start..end).all(|index| point(&left, index) == point(&right, index)),
        };
        if !equal {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Preserve an exceptional native UCS4 value in a private Python error payload.
/// Normal serialization never creates this intermediate Python string. Every
/// source copy finishes before public Unicode writes or a shared checkpoint;
/// the incomplete string is not published or passed to callbacks.
pub(crate) fn from_ucs4<'py>(
    py: Python<'py>,
    count: usize,
    swap: bool,
    budget: &dyn crate::control::Checkpoint,
    mut read: impl FnMut(usize, &mut [u8]) -> PyResult<()>,
) -> PyResult<Bound<'py, pyo3::types::PyString>> {
    crate::control::check(py, budget)?;
    let size = isize::try_from(count).map_err(|_| crate::errors::memory_error(py))?;
    // PyUnicode_New needs the real storage class. An overstated maxchar can
    // make equal ordinary strings compare unequal. Only this exceptional path
    // makes a bounded native scan before allocating the canonical payload.
    let mut chunk = [0u8; 4096];
    let mut start = 0;
    let mut maximum = 0;
    while start < count {
        crate::control::check(py, budget)?;
        let length = (count - start).min(chunk.len() / 4);
        read(start, &mut chunk[..length * 4])?;
        for bytes in chunk[..length * 4].as_chunks::<4>().0 {
            let point = u32::from_ne_bytes(*bytes);
            maximum = maximum.max(if swap { point.swap_bytes() } else { point });
        }
        start += length;
    }
    let maxchar = match maximum {
        0..=0x7f => 0x7f,
        0x80..=0xff => 0xff,
        0x100..=0xffff => 0xffff,
        0x10000..=0x10ffff => 0x10ffff,
        _ => {
            return Err(errors::builtin_message::<pyo3::exceptions::PyValueError>(
                py,
                "native UCS4 source contains a codepoint outside Unicode's range",
            ));
        }
    };
    // SAFETY: size is nonnegative and maxchar is a legal Unicode maximum. The
    // new exact str stays uniquely owned and private until every character has
    // been initialized with the public setter (surrogates are valid str data).
    let output =
        unsafe { Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyUnicode_New(size, maxchar)) }?;
    start = 0;
    while start < count {
        crate::control::check(py, budget)?;
        let length = (count - start).min(chunk.len() / 4);
        read(start, &mut chunk[..length * 4])?;
        for (index, bytes) in chunk[..length * 4].as_chunks::<4>().0.iter().enumerate() {
            let point = u32::from_ne_bytes(*bytes);
            let point = if swap { point.swap_bytes() } else { point };
            // SAFETY: index is inside this unique unpublished Unicode object.
            // The public API validates the codepoint and preserves its actual
            // error for a physically invalid value beyond Unicode's range.
            if unsafe {
                pyo3::ffi::PyUnicode_WriteChar(output.as_ptr(), (start + index) as isize, point)
            } < 0
            {
                return Err(PyErr::fetch(py));
            }
        }
        start += length;
    }
    crate::control::check(py, budget)?;
    output
        .cast_into::<pyo3::types::PyString>()
        .map_err(Into::into)
}

/// Publish already owned UTF-8 for a required source protocol or diagnostic.
/// Long metadata is scanned and initialized in bounded attached work units;
/// the partially initialized exact str is never visible to a callback.
pub(crate) fn from_utf8<'py>(
    py: Python<'py>,
    value: &str,
    budget: &dyn crate::control::Checkpoint,
) -> PyResult<Bound<'py, pyo3::types::PyString>> {
    crate::control::check(py, budget)?;
    if value.len() <= crate::control::WORK_BYTES {
        return pyo3::types::PyString::from_bytes(py, value.as_bytes());
    }
    let mut count = 0usize;
    let mut maximum = 0u32;
    native_fragments(py, value, Some(budget), |_, text| {
        for point in text.chars() {
            count = count
                .checked_add(1)
                .ok_or_else(|| errors::memory_error(py))?;
            maximum = maximum.max(u32::from(point));
        }
        Ok(())
    })?;
    let count = isize::try_from(count).map_err(|_| errors::memory_error(py))?;
    let maximum = match maximum {
        0..=0x7f => 0x7f,
        0x80..=0xff => 0xff,
        0x100..=0xffff => 0xffff,
        _ => 0x10ffff,
    };
    // SAFETY: exact length and a legal accurate Unicode storage class were
    // derived above. This unique object remains unpublished until filled.
    let output =
        unsafe { Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyUnicode_New(count, maximum)) }?;
    for (index, point) in value.chars().enumerate() {
        if index.is_multiple_of(1024) {
            crate::control::check(py, budget)?;
        }
        // SAFETY: every index is within the private, uniquely owned string and
        // every scalar belongs to its original valid UTF-8 source.
        if unsafe {
            pyo3::ffi::PyUnicode_WriteChar(output.as_ptr(), index as isize, u32::from(point))
        } < 0
        {
            return Err(PyErr::fetch(py));
        }
    }
    crate::control::check(py, budget)?;
    output
        .cast_into::<pyo3::types::PyString>()
        .map_err(Into::into)
}

/// Consume owned UTF-8 in bounded complete-character fragments, independently
/// of the output syntax or original Python source type.
pub(crate) fn native_fragments(
    py: Python<'_>,
    text: &str,
    budget: Option<&dyn Checkpoint>,
    mut consume: impl FnMut(usize, &str) -> PyResult<()>,
) -> PyResult<()> {
    if text.len() <= crate::control::WORK_BYTES {
        crate::control::bytes(py, budget, text.len())?;
        return consume(0, text);
    }
    let mut start = 0;
    while start < text.len() {
        crate::control::checkpoint(py, budget)?;
        let end = text.floor_char_boundary(
            start
                .saturating_add(crate::control::WORK_BYTES)
                .min(text.len()),
        );
        consume(start, &text[start..end])?;
        start = end;
    }
    crate::control::checkpoint(py, budget)
}

/// Read immutable base storage, reusing bounded cached UTF-8 when suitable.
/// A target error is translated at the boundary with exact source coordinates.
pub(crate) fn write<C: Consumer + ?Sized>(
    source: &Bound<'_, PyString>,
    target: &mut C,
    context: &C::Context,
    budget: Option<&dyn Checkpoint>,
    encoding_label: &str,
    failure: impl FnMut(C::Error, usize, &str) -> PyErr,
) -> PyResult<()> {
    read_write_text(
        source,
        &mut (target, failure),
        budget,
        encoding_label,
        |(target, failure), text| {
            target
                .write(ScalarRef::Text(text), context)
                .map_err(|error| failure(error, 0, text))
        },
        |(target, failure), part| match part {
            TextPart::Start => target
                .text_start(None, context)
                .map_err(|error| failure(error, 0, "")),
            TextPart::Fragment(position, text) => target
                .text_fragment(text, context)
                .map_err(|error| failure(error, position, text)),
            TextPart::End(position) => target
                .text_end(context)
                .map_err(|error| failure(error, position, "")),
        },
    )
}

// Keep the write path's single-codepoint surrogate diagnostic for short and
// long strings. read_text uses its separate complete-run diagnostics.
fn read_write_text<S>(
    source: &Bound<'_, PyString>,
    state: &mut S,
    budget: Option<&dyn Checkpoint>,
    encoding_label: &str,
    on_short: impl FnOnce(&mut S, &str) -> PyResult<()>,
    mut on_part: impl FnMut(&mut S, TextPart<'_>) -> PyResult<()>,
) -> PyResult<()> {
    let mut data = std::ptr::null();
    let mut checkpoint_length = 0;
    // SAFETY: source owns an immutable canonical str. The shim borrows
    // canonical ASCII bytes or CPython's UTF-8 representation for this
    // owner's lifetime. Non-ASCII input requiring a checkpoint defers
    // conversion to the caller.
    let length = unsafe {
        sqlaero_unicode_window(
            source.as_ptr(),
            CHARACTERS as isize,
            &mut data,
            &mut checkpoint_length,
        )
    };
    if length >= 0 {
        if checkpoint_length != 0 {
            crate::control::bytes(
                source.py(),
                budget,
                (checkpoint_length as usize).saturating_mul(4),
            )?;
        }
        let text = if data.is_null() {
            source
                .to_str()
                .map_err(|error| window_error(source, encoding_label, error))?
        } else {
            // SAFETY: a nonnull data pointer identifies valid UTF-8 bytes
            // borrowed from source, with the exact initialized byte length.
            unsafe {
                std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                    data.cast(),
                    length as usize,
                ))
            }
        };
        return on_short(state, text);
    }
    if length == -2 {
        return Err(window_error(
            source,
            encoding_label,
            PyErr::fetch(source.py()),
        ));
    }
    read_long_text(
        source,
        (base_storage(source)?, &mut String::new()),
        budget,
        encoding_label,
        InvalidScalar::Single,
        |part| on_part(state, part).map_err(TextFailure::Python),
        std::convert::identity,
    )
}

/// A bounded stream of complete UTF-8 fragments and their source positions.
pub(crate) enum TextPart<'a> {
    Start,
    Fragment(usize, &'a str),
    End(usize),
}

/// A consumer can request validation of the remaining wide source before reporting its error.
pub(crate) enum TextFailure<E> {
    Python(PyErr),
    CheckSurrogateFirst(E),
}

/// Borrow short text directly or stream long text with complete surrogate-run diagnostics.
pub(crate) fn read_text<E, S>(
    source: &Bound<'_, PyString>,
    state: &mut S,
    budget: &dyn Checkpoint,
    encoding_label: &str,
    on_short: impl FnOnce(&mut S, &str) -> Result<(), E>,
    mut on_long_part: impl FnMut(&mut S, TextPart<'_>) -> Result<(), TextFailure<E>>,
    on_error: impl FnMut(E) -> PyErr,
) -> PyResult<()> {
    let data = base_storage(source)?;
    let length = match data {
        PyStringData::Ucs1(values) => values.len(),
        PyStringData::Ucs2(values) => values.len(),
        PyStringData::Ucs4(values) => values.len(),
    };
    if length <= CHARACTERS {
        crate::control::bytes(source.py(), Some(budget), length.saturating_mul(4))?;
        let text = match data {
            PyStringData::Ucs1(values) if is_ascii(source) => {
                // SAFETY: the ASCII flag proves these immutable codepoints
                // are already the exact UTF-8 byte sequence.
                unsafe { std::str::from_utf8_unchecked(values) }
            }
            _ => borrow_utf8(source, encoding_label)?,
        };
        return on_short(state, text).map_err(on_error);
    }

    read_long_text(
        source,
        (data, &mut String::new()),
        Some(budget),
        encoding_label,
        InvalidScalar::Run,
        |part| on_long_part(state, part),
        on_error,
    )
}

fn base_storage<'a>(source: &'a Bound<'_, PyString>) -> PyResult<PyStringData<'a>> {
    // SAFETY: this is an owned true str or subclass; its canonical codepoint
    // storage is immutable and remains owned for every borrowed slice and
    // signal checkpoint. Supported CPython >=3.13 needs no legacy readiness
    // conversion. PyO3 handles each pinned ABI's layout; all eight supported
    // targets are little-endian x86_64/aarch64 and must be covered by CI. No raw
    // view is detached, stored globally or retained by the native consumer.
    unsafe { source.data() }
}

fn is_ascii(source: &Bound<'_, PyString>) -> bool {
    // SAFETY: source is a live str and its canonical ASCII flag is immutable.
    unsafe { sqlaero_unicode_is_ascii(source.as_ptr()) != 0 }
}

/// Stream confidential text without caching a full UTF-8 copy. Reserve the
/// largest window before writing any secret so growth cannot leave old bytes.
pub(crate) fn secret_fragments(
    source: &Bound<'_, PyString>,
    scratch: &mut zeroize::Zeroizing<String>,
    redact: fn(Python<'_>, PyErr) -> PyErr,
    mut consume: impl FnMut(&str) -> PyResult<()>,
) -> PyResult<()> {
    let py = source.py();
    let data = base_storage(source)?;
    let size = match data {
        PyStringData::Ucs1(_) if is_ascii(source) => 0,
        PyStringData::Ucs1(v) => v.len(),
        PyStringData::Ucs2(v) => v.len(),
        PyStringData::Ucs4(v) => v.len(),
    };
    scratch
        .try_reserve_exact(size.min(CHARACTERS) * 4)
        .map_err(|_| errors::memory_error(py))?;
    read_long_text(
        source,
        (data, scratch),
        None,
        "utf-8",
        InvalidScalar::Secret(redact),
        |part| {
            if let TextPart::Fragment(_, text) = part {
                consume(text).map_err(TextFailure::Python)?;
            }
            Ok(())
        },
        std::convert::identity,
    )
}

enum InvalidScalar {
    Single,
    Run,
    Secret(fn(Python<'_>, PyErr) -> PyErr),
}

#[inline(never)]
fn read_long_text<E>(
    source: &Bound<'_, PyString>,
    (data, buffer): (PyStringData<'_>, &mut String),
    budget: Option<&dyn Checkpoint>,
    encoding_label: &str,
    invalid: InvalidScalar,
    mut consume: impl FnMut(TextPart<'_>) -> Result<(), TextFailure<E>>,
    mut on_error: impl FnMut(E) -> PyErr,
) -> PyResult<()> {
    let py = source.py();
    let mut python_error = |failure| match failure {
        TextFailure::Python(error) => error,
        TextFailure::CheckSurrogateFirst(error) => on_error(error),
    };
    crate::control::checkpoint(py, budget)?;
    consume(TextPart::Start).map_err(&mut python_error)?;

    let mut position = 0;
    // Four UTF-8 bytes per source codepoint prove the bounded scratch size.
    macro_rules! chunks {
        ($values:expr) => {{
            let points = $values;
            for values in points.chunks(CHARACTERS) {
                checkpoint(py, budget)?;
                utf8::codepoints(values, buffer).map_err(|error| match error {
                    EncodeError::CodePoint { index, .. } if matches!(invalid, InvalidScalar::Run) => {
                        let start = position + index;
                        surrogate_error(source, encoding_label, start, &points[start..], budget)
                            .unwrap_or_else(std::convert::identity)
                    }
                    EncodeError::CodePoint { index, .. } => {
                        let error = encode_error(
                            source,
                            encoding_label,
                            position + index,
                            position + index + 1,
                            "surrogates and invalid Unicode codepoints are not valid input characters",
                        );
                        // Only native encoding failures own the secret input. A
                        // signal handler can raise the same exception class.
                        match invalid {
                            InvalidScalar::Secret(redact) => redact(py, error),
                            _ => error,
                        }
                    }
                    EncodeError::Capacity(_) => errors::memory_error(py),
                })?;
                let result = consume(TextPart::Fragment(position, buffer));
                position += values.len();
                if let Err(failure) = result {
                    if matches!(failure, TextFailure::CheckSurrogateFirst(_)) {
                        check_surrogate_suffix(
                            source,
                            encoding_label,
                            position,
                            &points[position..],
                            budget,
                        )?;
                    }
                    return Err(python_error(failure));
                }
            }
        }};
    }
    match data {
        PyStringData::Ucs1(values) => {
            let ascii = is_ascii(source);
            for values in values.chunks(CHARACTERS) {
                crate::control::checkpoint(py, budget)?;
                let text = if ascii || values.is_ascii() {
                    // SAFETY: this bounded immutable source chunk passed
                    // the header flag or is_ascii. Its owner stays live.
                    unsafe { std::str::from_utf8_unchecked(values) }
                } else {
                    utf8::latin1(values, buffer).map_err(|_| errors::memory_error(py))?;
                    buffer.as_str()
                };
                consume(TextPart::Fragment(position, text)).map_err(&mut python_error)?;
                position += values.len();
            }
        }
        PyStringData::Ucs2(values) => chunks!(values),
        PyStringData::Ucs4(values) => chunks!(values),
    }
    crate::control::checkpoint(py, budget)?;
    consume(TextPart::End(position)).map_err(&mut python_error)?;
    crate::control::checkpoint(py, budget)
}

#[cold]
fn window_error(source: &Bound<'_, PyString>, encoding_label: &str, error: PyErr) -> PyErr {
    if !error.is_instance_of::<PyUnicodeEncodeError>(source.py()) {
        return error;
    }
    // SAFETY: source still owns the immutable canonical storage used to
    // locate the first surrogate in codepoint coordinates.
    match unsafe { source.data() } {
        Ok(storage) => invalid_scalar(source, &storage, encoding_label, error),
        Err(_) => error,
    }
}

#[cold]
fn invalid_scalar(
    source: &Bound<'_, PyString>,
    data: &PyStringData<'_>,
    encoding_label: &str,
    original: PyErr,
) -> PyErr {
    let invalid = match data {
        PyStringData::Ucs1(_) => None,
        PyStringData::Ucs2(values) => values.iter().position(|&value| is_surrogate(value)),
        PyStringData::Ucs4(values) => values.iter().position(|&value| is_surrogate(value)),
    };
    invalid.map_or(original, |index| {
        encode_error(
            source,
            encoding_label,
            index,
            index + 1,
            "surrogates are not valid input characters",
        )
    })
}

// A complete surrogate diagnostic may take precedence over a consumer failure.
// An interruption ends the scan and leaves the established error in place.
#[cold]
fn check_surrogate_suffix<T: Copy + Into<u32>>(
    source: &Bound<'_, PyString>,
    encoding: &str,
    position: usize,
    points: &[T],
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    let mut scanned = 0;
    for chunk in points.chunks(CHARACTERS) {
        if checkpoint(source.py(), budget).is_err() {
            return Ok(());
        }
        if let Some(index) = chunk.iter().position(|&point| is_surrogate(point)) {
            return surrogate_error(
                source,
                encoding,
                position + scanned + index,
                &points[scanned + index..],
                budget,
            )
            .map_or(Ok(()), Err);
        }
        scanned += chunk.len();
    }
    Ok(())
}

fn is_surrogate(point: impl Into<u32>) -> bool {
    (0xD800..=0xDFFF).contains(&point.into())
}

// CPython reports the entire first contiguous surrogate run, even across
// conversion windows. The first codepoint has already been located.
fn surrogate_error<T: Copy + Into<u32>>(
    source: &Bound<'_, PyString>,
    encoding: &str,
    start: usize,
    points: &[T],
    budget: Option<&dyn Checkpoint>,
) -> PyResult<PyErr> {
    let mut end = start;
    for (index, chunk) in points.chunks(CHARACTERS).enumerate() {
        if index != 0 {
            checkpoint(source.py(), budget)?;
        }
        if let Some(length) = chunk.iter().position(|&point| !is_surrogate(point)) {
            end += length;
            break;
        }
        end += chunk.len();
    }
    Ok(encode_error(
        source,
        encoding,
        start,
        end,
        "surrogates are not valid input characters",
    ))
}

/// Borrow immutable UTF-8 directly; translate exceptional input off this path.
#[inline]
pub(crate) fn borrow_utf8<'a>(
    source: &'a Bound<'_, PyString>,
    encoding: &str,
) -> PyResult<&'a str> {
    source
        .to_str()
        .map_err(|error| unicode_error(source, encoding, error))
}

#[cold]
fn unicode_error(source: &Bound<'_, PyString>, encoding: &str, error: PyErr) -> PyErr {
    let py = source.py();
    if error.is_instance_of::<PyUnicodeEncodeError>(py) {
        let native = error.value(py);
        let positions = native
            .getattr("start")
            .and_then(|start| start.extract::<usize>())
            .and_then(|start| {
                native
                    .getattr("end")?
                    .extract::<usize>()
                    .map(|end| (start, end))
            });
        if let Ok((start, end)) = positions {
            return encode_error(
                source,
                encoding,
                start,
                end,
                "surrogates are not valid input characters",
            );
        }
    }
    error
}

/// Build a Unicode encoding error with positions in the original Python string.
pub(crate) fn encode_error(
    source: &Bound<'_, PyString>,
    encoding: &str,
    start: usize,
    end: usize,
    reason: &str,
) -> PyErr {
    let py = source.py();
    let make = || -> PyResult<Bound<'_, PyAny>> {
        let arguments = crate::py_util::tuple_from_ready(
            py,
            [
                PyString::from_bytes(py, encoding.as_bytes())?.into_any(),
                source.as_any().clone(),
                python_index(py, start)?,
                python_index(py, end)?,
                PyString::from_bytes(py, reason.as_bytes())?.into_any(),
            ],
        )?;
        py.get_type::<PyUnicodeEncodeError>().call1(arguments)
    };
    match make() {
        Ok(value) => PyErr::from_value(value),
        Err(error) => error,
    }
}

/// Convert a UTF-8 byte offset to its source character position in bounded work units.
pub(crate) fn char_position_at_byte(
    py: Python<'_>,
    text: &str,
    byte_offset: usize,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<usize> {
    let prefix = text.get(..byte_offset).ok_or_else(|| {
        errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(
            py,
            "text codec returned an invalid source byte position",
        )
    })?;
    let mut position = 0;
    native_fragments(py, prefix, budget, |_, fragment| {
        position += fragment.chars().count();
        Ok(())
    })?;
    Ok(position)
}
