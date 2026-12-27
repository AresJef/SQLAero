#![deny(unsafe_code)]
//! Bounded Escape previews formatted only through the shared fallible writer.

use std::fmt::{self, Write};

use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyBytes, PyDate, PyDateAccess, PyDateTime, PyDelta, PyFloat, PyInt, PyString, PyTime,
    PyTimeAccess, PyTzInfoAccess,
};

use crate::{errors, py_util};
use sqlaero_transcode::decimal::{Digits, Header};

const TEXT_LIMIT: usize = 64;
const BINARY_LIMIT: usize = 32;
const INTEGER_BITS: usize = 512;

pub(crate) fn value(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let py = value.py();
    let type_name = py_util::unicode_prefix(&value.get_type().name()?, TEXT_LIMIT)?;
    let name = text(type_name.to_str()?);
    if let Ok(string) = value.cast_exact::<PyString>() {
        let length = py_util::unicode_length(string)?;
        let prefix = py_util::unicode_prefix(string, TEXT_LIMIT)?;
        // Exact str repr also escapes lone surrogates without a UTF-8 conversion.
        let quoted = prefix.repr()?;
        let suffix = if length > TEXT_LIMIT {
            " [truncated]"
        } else {
            ""
        };
        return errors::message(
            py,
            format_args!(
                "{name} {}{suffix} (original length {length})",
                quoted.to_str()?
            ),
        );
    }
    if value.is_exact_instance_of::<PyBytes>() {
        let preview = binary_diagnostic("bytes", py_util::bytes_native(value)?, BINARY_LIMIT);
        return errors::message(py, format_args!("{preview}"));
    }
    if value.is_exact_instance_of::<PyInt>() {
        let bits = py_util::int_bit_length_native(value)?;
        if bits > INTEGER_BITS {
            return errors::message(py, format_args!("int ({bits} bits; value preview omitted)"));
        }
    }
    if value.is_none()
        || value.is_exact_instance_of::<PyBool>()
        || value.is_exact_instance_of::<PyInt>()
        || value.is_exact_instance_of::<PyFloat>()
        || value.is_exact_instance_of::<PyDate>()
        || value.is_exact_instance_of::<PyDelta>()
    {
        let preview = value.repr()?;
        return errors::message(py, format_args!("{name} {}", preview.to_str()?));
    }
    if value.is_exact_instance_of::<PyDateTime>() {
        let value = value.cast::<PyDateTime>()?;
        return errors::message(
            py,
            format_args!(
                "datetime {:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06} (tzinfo {})",
                value.get_year(),
                value.get_month(),
                value.get_day(),
                value.get_hour(),
                value.get_minute(),
                value.get_second(),
                value.get_microsecond(),
                if value.get_tzinfo().is_some() {
                    "present; not formatted"
                } else {
                    "None"
                },
            ),
        );
    }
    if value.is_exact_instance_of::<PyTime>() {
        let value = value.cast::<PyTime>()?;
        return errors::message(
            py,
            format_args!(
                "time {:02}:{:02}:{:02}.{:06} (tzinfo not formatted)",
                value.get_hour(),
                value.get_minute(),
                value.get_second(),
                value.get_microsecond(),
            ),
        );
    }
    errors::message(py, format_args!("{name} (value preview omitted)"))
}

/// Borrow the bounded raw preview; formatting itself creates no intermediate
/// String and never calls Python or scans the complete field.
pub(crate) struct BinaryPreview<'a> {
    name: &'a str,
    value: &'a [u8],
    maximum: usize,
}

impl fmt::Display for BinaryPreview<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} b'", text(self.name))?;
        for byte in self.value.iter().take(self.maximum) {
            for ascii in std::ascii::escape_default(*byte) {
                formatter.write_char(char::from(ascii))?;
            }
        }
        write!(
            formatter,
            "'{} (original length {})",
            if self.value.len() > self.maximum {
                " [truncated]"
            } else {
                ""
            },
            self.value.len()
        )
    }
}

pub(crate) fn binary_diagnostic<'a>(
    name: &'a str,
    value: &'a [u8],
    maximum: usize,
) -> BinaryPreview<'a> {
    BinaryPreview {
        name,
        value,
        maximum: maximum.min(BINARY_LIMIT),
    }
}

/// Attach a bounded preview of the original components to the error.
pub(crate) fn attach_preview_note(
    py: Python<'_>,
    error: &PyErr,
    header: Header,
    digits: Digits<'_>,
) {
    // The established comma-separated list uses 48 of the 64 scalars.
    let mut preview = [0; 16];
    if let Ok(n) = digits.preview(header, &mut preview) {
        errors::note_format(
            py,
            error,
            format_args!(
                "failed Decimal components: sign={}, digits={:?}{} ({} digits), exponent={}",
                u8::from(header.negative()),
                &preview[..n],
                if header.digits() > preview.len() {
                    " [truncated]"
                } else {
                    ""
                },
                header.digits(),
                header.exponent(),
            ),
        );
    }
}

/// Escape a bounded prefix while keeping printable Unicode readable.
pub(crate) fn text(value: &str) -> impl fmt::Display + '_ {
    SingleLine { value, path: false }
}

/// Preserve both ends of a long path without scanning its middle.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "path consumers migrate separately from input previews"
    )
)]
pub(crate) fn path(value: &str) -> impl fmt::Display + '_ {
    SingleLine { value, path: true }
}

struct SingleLine<'a> {
    value: &'a str,
    path: bool,
}

impl fmt::Display for SingleLine<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let limit = if self.path { 256 } else { TEXT_LIMIT };
        let Some((end, _)) = self.value.char_indices().nth(limit) else {
            return escaped(formatter, self.value);
        };
        if self.path {
            let head = self.value.char_indices().nth(96).ok_or(fmt::Error)?.0;
            let tail = self.value.char_indices().nth_back(143).ok_or(fmt::Error)?.0;
            escaped(formatter, &self.value[..head])?;
            formatter.write_str("...")?;
            escaped(formatter, &self.value[tail..])
        } else {
            escaped(formatter, &self.value[..end])?;
            formatter.write_str("…")
        }
    }
}

fn escaped(formatter: &mut fmt::Formatter<'_>, value: &str) -> fmt::Result {
    for character in value.chars() {
        for escaped in character.escape_debug() {
            formatter.write_char(escaped)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_unicode_before_escaping_and_keeps_both_path_ends() {
        let head = "😀".repeat(96);
        let tail = "漢".repeat(144);
        let short = format!("{head}{}{tail}", "x".repeat(16));
        assert_eq!(path(&short).to_string(), short);
        let long = format!("{head}{}{tail}", "\n".repeat(100_000));
        assert_eq!(path(&long).to_string(), format!("{head}...{tail}"));
        let prefix = "é".repeat(63);
        assert_eq!(
            text(&format!("{prefix}\nx")).to_string(),
            format!("{prefix}\\n…")
        );
        assert_eq!(
            text("\r\t\u{2028}\u{2029}").to_string(),
            r"\r\t\u{2028}\u{2029}"
        );
    }
}
