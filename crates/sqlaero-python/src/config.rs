//! Strict boundary configuration, shared path parsing and reusable TLS material.

use crate::py_util::{self, SignedInteger};
use pyo3::exceptions::{PyTypeError, PyUnicodeEncodeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyFloat, PyInt, PyString};

use rustls_pki_types::ServerName;
use sqlaero_core::transport::tls::materials::{CA_LIMIT, MATERIAL_LIMIT, MaterialReadError};
use sqlaero_core::{
    config::size,
    transport::tls::{self, Mode, TlsEndpointError, TlsPolicy, Version},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// A real presence marker: explicit Python None is never mistaken for omission.
#[derive(Default)]
pub(crate) struct Argument<'py>(pub(crate) Option<Bound<'py, PyAny>>);
impl<'py> FromPyObject<'_, 'py> for Argument<'py> {
    type Error = PyErr;
    fn extract(value: Borrowed<'_, 'py, PyAny>) -> PyResult<Self> {
        Ok(Self(Some(value.to_owned())))
    }
}
pub(crate) fn kwarg_name<'a>(key: &'a Bound<'_, PyAny>) -> PyResult<&'a str> {
    key.cast::<PyString>()?.to_str().map_err(|error| {
        if error.is_instance_of::<PyUnicodeEncodeError>(key.py()) {
            crate::errors::builtin_message::<PyTypeError>(key.py(), "invalid keyword name")
        } else {
            error
        }
    })
}

pub(crate) fn boolean(value: &Bound<'_, PyAny>, name: &str) -> PyResult<bool> {
    let py = value.py();
    if !value.is_exact_instance_of::<PyBool>() {
        return Err(crate::errors::builtin_format::<PyTypeError>(
            py,
            format_args!("{name} must be bool"),
        ));
    }
    value.extract()
}
pub(crate) fn text(value: &Bound<'_, PyAny>, name: &str, empty: bool) -> PyResult<String> {
    let py = value.py();
    let value = value
        .cast::<PyString>()
        .map_err(|_| {
            crate::errors::builtin_format::<PyTypeError>(py, format_args!("{name} must be str"))
        })?
        .to_str()?;
    if (!empty && value.is_empty()) || value.contains('\0') {
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!(
                "{name} must {}contain no NUL",
                if empty { "" } else { "be nonempty and " }
            ),
        ));
    }
    py_util::copy_str(py, value)
}
pub(crate) fn optional_text(
    value: Option<&Bound<'_, PyAny>>,
    name: &str,
    empty: bool,
) -> PyResult<Option<String>> {
    value
        .filter(|value| !value.is_none())
        .map(|value| text(value, name, empty))
        .transpose()
}
// Windows stores at most four WTF-8 bytes per Python code point. Reserve
// the whole destination fallibly, keeping temporary wide storage fixed-size.
#[cfg(any(windows, test))]
fn wide_destination(py: Python<'_>, length: usize) -> PyResult<std::ffi::OsString> {
    let capacity = length
        .checked_mul(4)
        .ok_or_else(|| crate::errors::memory_error(py))?;
    let mut path = std::ffi::OsString::new();
    path.try_reserve_exact(capacity)
        .map_err(|_| crate::errors::memory_error(py))?;
    Ok(path)
}

#[cfg(any(windows, test))]
fn windows_path(
    text: &Bound<'_, PyString>,
    mut from_wide: impl FnMut(&[u16]) -> std::ffi::OsString,
) -> PyResult<PathBuf> {
    let py = text.py();
    match text.to_str() {
        Ok(value) => return Ok(PathBuf::from(py_util::copy_str(py, value)?)),
        Err(error) if error.is_instance_of::<PyUnicodeEncodeError>(py) => (),
        Err(error) => return Err(error),
    }
    // SAFETY: the attached string stays alive for the entire conversion.
    let length = unsafe { pyo3::ffi::PyUnicode_GetLength(text.as_ptr()) };
    let length = usize::try_from(length).map_err(|_| PyErr::fetch(py))?;
    let mut path = wide_destination(py, length)?;
    let mut units = [0_u16; 256];
    let mut used = 0;
    for index in 0..length {
        if index % 4096 == 0 {
            py.check_signals()?;
        }
        // SAFETY: the immutable Unicode object owns this in-bounds code point.
        let point = unsafe { pyo3::ffi::PyUnicode_ReadChar(text.as_ptr(), index as isize) };
        if point == u32::MAX {
            return Err(PyErr::fetch(py));
        }
        // Keep an explicit high/low pair together even if Python stored it as
        // two code points. A non-BMP scalar also needs two contiguous slots.
        let continues_pair = used > 0
            && (0xd800..=0xdbff).contains(&units[used - 1])
            && (0xdc00..=0xdfff).contains(&point);
        if used >= units.len() - 1 && !continues_pair {
            path.push(from_wide(&units[..used]));
            used = 0;
        }
        if point <= 0xffff {
            units[used] = point as u16;
            used += 1;
        } else {
            let pair = point - 0x10000;
            units[used] = 0xd800 | (pair >> 10) as u16;
            units[used + 1] = 0xdc00 | (pair & 0x3ff) as u16;
            used += 2;
        }
    }
    if used != 0 {
        path.push(from_wide(&units[..used]));
    }
    Ok(PathBuf::from(path))
}

pub(crate) fn check_path(value: &Bound<'_, PyAny>, name: &str) -> PyResult<()> {
    if value.is_instance_of::<PyString>() {
        return Ok(());
    }
    if value.is_instance_of::<PyBytes>()
        || value.is_instance_of::<pyo3::types::PyByteArray>()
        || !py_util::check_path_capable(value)?
    {
        return Err(crate::errors::builtin_format::<PyTypeError>(
            value.py(),
            format_args!(
                "{name} must be str or os.PathLike; bare bytes and bytearray are not accepted"
            ),
        ));
    }
    Ok(())
}

pub(crate) fn path(value: &Bound<'_, PyAny>, name: &str) -> PyResult<PathBuf> {
    check_path(value, name)?;
    checked_path(value, name)
}

pub(crate) fn checked_path(value: &Bound<'_, PyAny>, name: &str) -> PyResult<PathBuf> {
    let py = value.py();
    // Invoke the path protocol exactly once. CPython's filesystem decoder
    // handles a PathLike returning bytes without interpreting it as PEM data.
    // Convert the normalized path without a second user callback.
    let normalized = if value.is_instance_of::<PyString>() {
        value.clone()
    } else {
        unsafe {
            // SAFETY: Python is attached and value remains owned across the call.
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyOS_FSPath(value.as_ptr()))?
        }
    };
    if name == "server_public_key"
        && let Ok(text) = normalized.cast::<PyString>()
    {
        secret_utf8(py, name, text.to_str())?;
    }
    let normalized = if let Ok(bytes) = normalized.cast::<PyBytes>() {
        let bytes = bytes.as_bytes();
        unsafe {
            // SAFETY: the borrowed bytes remain alive, their PyBytes length is
            // representable as Py_ssize_t, and CPython reports decoding errors.
            Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                pyo3::ffi::PyUnicode_DecodeFSDefaultAndSize(
                    bytes.as_ptr().cast(),
                    bytes.len() as pyo3::ffi::Py_ssize_t,
                ),
            )?
        }
    } else {
        normalized
    };
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: the filesystem protocol above produced attached Unicode.
        // CPython returns owned bytes or the original filesystem encoding error.
        let encoded = unsafe {
            Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                pyo3::ffi::PyUnicode_EncodeFSDefault(normalized.as_ptr()),
            )?
            .cast_into::<PyBytes>()?
        };
        let bytes = encoded.as_bytes();
        let mut owned = std::ffi::OsString::new();
        owned
            .try_reserve_exact(bytes.len())
            .map_err(|_| crate::errors::memory_error(py))?;
        owned.push(std::ffi::OsStr::from_bytes(bytes));
        PathBuf::from(owned)
    };
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::OsStringExt;
        windows_path(
            normalized.cast::<PyString>()?,
            std::ffi::OsString::from_wide,
        )?
    };
    #[cfg(not(any(unix, windows)))]
    let path = PathBuf::from(py_util::copy_str(
        py,
        normalized.cast::<PyString>()?.to_str()?,
    )?);
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} must be a nonempty filesystem path without NUL"),
        ));
    }
    Ok(path)
}
pub(crate) fn optional_path(
    value: Option<&Bound<'_, PyAny>>,
    name: &str,
) -> PyResult<Option<PathBuf>> {
    value
        .filter(|value| !value.is_none())
        .map(|value| path(value, name))
        .transpose()
}
fn integer<'a, 'py>(
    value: &'a Bound<'py, PyAny>,
    name: &str,
    positive: bool,
) -> PyResult<&'a Bound<'py, PyInt>> {
    let py = value.py();
    let integer = value
        .cast::<PyInt>()
        .ok()
        .filter(|_| !value.is_instance_of::<PyBool>())
        .ok_or_else(|| {
            let kind = if positive {
                "a positive int"
            } else {
                "a nonnegative int"
            };
            crate::errors::builtin_format::<PyTypeError>(
                py,
                format_args!("{name} must be {kind}; bool is not accepted"),
            )
        })?;
    let (number, overflow) = py_util::int_with_overflow(value)?;
    if overflow < 0 || (overflow == 0 && (number < 0 || positive && number == 0)) {
        let requirement = if positive {
            "greater than zero"
        } else {
            "nonnegative"
        };
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} must be {requirement}"),
        ));
    }
    Ok(integer)
}

pub(crate) fn nonneg_int<'a, 'py>(
    value: &'a Bound<'py, PyAny>,
    name: &str,
) -> PyResult<&'a Bound<'py, PyInt>> {
    integer(value, name, false)
}

pub(crate) fn positive_int<'a, 'py>(
    value: &'a Bound<'py, PyAny>,
    name: &str,
) -> PyResult<&'a Bound<'py, PyInt>> {
    integer(value, name, true)
}

pub(crate) fn positive_int_i128(value: &Bound<'_, PyAny>, name: &str) -> PyResult<i128> {
    bounded_positive(value, name, || {
        crate::errors::builtin_format::<PyValueError>(
            value.py(),
            format_args!("{name} exceeds the supported integer range"),
        )
    })
}

pub(crate) fn bounded_int(value: &Bound<'_, PyAny>, name: &str, maximum: u64) -> PyResult<u64> {
    let number = positive_int_i128(value, name)?;
    if number > i128::from(maximum) {
        return Err(crate::errors::builtin_format::<PyValueError>(
            value.py(),
            format_args!("{name} must be in 1..{maximum}"),
        ));
    }
    Ok(number as u64)
}

pub(crate) fn nonempty_sequence<'py>(
    value: &Bound<'py, PyAny>,
    name: &str,
) -> PyResult<Bound<'py, pyo3::types::PyTuple>> {
    let py = value.py();
    let sequence = py_util::snapshot_list_or_tuple(value, || {
        crate::errors::builtin_format::<PyTypeError>(
            py,
            format_args!("{name} must be a list or tuple"),
        )
    })?;
    if sequence.is_empty() {
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} cannot be an empty collection"),
        ));
    }
    Ok(sequence)
}

pub(crate) fn exact_token<'a>(value: &'a Bound<'_, PyAny>, name: &str) -> PyResult<&'a str> {
    let token = value
        .cast::<PyString>()
        .map_err(|_| {
            crate::errors::builtin_format::<PyTypeError>(
                value.py(),
                format_args!("{name} must be str"),
            )
        })?
        .to_str()?;
    if token.is_empty() || token.contains('\0') {
        return Err(crate::errors::builtin_format::<PyValueError>(
            value.py(),
            format_args!("{name} must be nonempty and contain no NUL"),
        ));
    }
    Ok(token)
}

pub(crate) enum NumericSetting {
    Integer(SignedInteger),
    Float(f64),
}

impl NumericSetting {
    pub(crate) fn object(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match self {
            Self::Integer(value) => Ok(value.to_python(py)?.into_any().unbind()),
            Self::Float(value) => Ok(py_util::float_f64(py, *value)?.into_any().unbind()),
        }
    }
}

pub(crate) fn retry_number(
    py: Python<'_>,
    argument: &Argument<'_>,
    name: &str,
    default: f64,
) -> PyResult<(f64, NumericSetting)> {
    let Some(value) = &argument.0 else {
        return Ok((default, NumericSetting::Float(default)));
    };
    let (number, setting) = if value.is_instance_of::<PyFloat>() {
        let number = py_util::float_native(value)?;
        (number, NumericSetting::Float(number))
    } else if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() {
        let value = nonneg_int(value, name)?;
        // The base descriptor reads integer storage without calling subclass hooks.
        let number = crate::errors::attribute(py.get_type::<PyInt>().as_any(), c"__float__")?
            .call1((value,))
            .map_err(|error| {
                if error.is_instance_of::<pyo3::exceptions::PyOverflowError>(py) {
                    crate::errors::builtin_format::<PyValueError>(
                        py,
                        format_args!("{name} cannot be represented safely"),
                    )
                } else {
                    error
                }
            })?;
        (
            py_util::float_native(&number)?,
            NumericSetting::Integer(SignedInteger::from_python(value.as_any())?),
        )
    } else {
        return Err(crate::errors::builtin_format::<PyTypeError>(
            py,
            format_args!("{name} must be int or float, not bool"),
        ));
    };
    if !number.is_finite() || number < 0.0 {
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} must be finite and nonnegative"),
        ));
    }
    Ok((number, setting))
}

pub(crate) fn positive_integer(value: &Bound<'_, PyAny>, name: &str) -> PyResult<SignedInteger> {
    SignedInteger::from_python(positive_int(value, name)?.as_any())
}

pub(crate) fn bounded_positive<T>(
    value: &Bound<'_, PyAny>,
    name: &str,
    overflow: impl FnOnce() -> PyErr,
) -> PyResult<T>
where
    T: for<'a, 'py> FromPyObject<'a, 'py, Error = PyErr>,
{
    let value = positive_int(value, name)?;
    value.extract::<T>().map_err(|error| {
        if error.is_instance_of::<pyo3::exceptions::PyOverflowError>(value.py()) {
            overflow()
        } else {
            error
        }
    })
}

pub(crate) fn timeout(value: Option<&Bound<'_, PyAny>>, name: &str) -> PyResult<Option<Duration>> {
    value
        .filter(|value| !value.is_none())
        .map(|value| {
            let py = value.py();
            let duration = if value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() {
                let seconds = bounded_positive(value, name, || {
                    crate::errors::builtin_format::<PyValueError>(
                        py,
                        format_args!("{name} cannot be represented safely as a client duration"),
                    )
                })?;
                Duration::from_secs(seconds)
            } else if value.is_instance_of::<PyFloat>() {
                let seconds = py_util::float_native(value)?;
                if !seconds.is_finite() || seconds < 1e-9 {
                    return Err(crate::errors::builtin_format::<PyValueError>(
                        py,
                        format_args!("{name} must be finite and at least 1 nanosecond"),
                    ));
                }
                Duration::try_from_secs_f64(seconds).map_err(|_| {
                    crate::errors::builtin_format::<PyValueError>(
                        py,
                        format_args!("{name} cannot be represented safely as a client duration"),
                    )
                })?
            } else {
                return Err(crate::errors::builtin_format::<PyTypeError>(
                    py,
                    format_args!("{name} must be int or float, or None; bool is not accepted"),
                ));
            };
            Instant::now().checked_add(duration).ok_or_else(|| {
                crate::errors::builtin_format::<PyValueError>(
                    py,
                    format_args!("{name} exceeds the platform's safe monotonic deadline range"),
                )
            })?;
            Ok(duration)
        })
        .transpose()
}

/// Materialize the saved duration without retaining the original Python input.
/// Whole seconds use int, subsecond values use float, and disabled uses None.
pub(crate) fn timeout_object<'py>(
    py: Python<'py>,
    value: Option<Duration>,
) -> PyResult<Bound<'py, PyAny>> {
    let Some(value) = value else {
        return Ok(py.None().into_bound(py));
    };
    if value.subsec_nanos() == 0 {
        py_util::int_u64(py, value.as_secs()).map(Bound::into_any)
    } else {
        py_util::float_f64(py, value.as_secs_f64()).map(Bound::into_any)
    }
}

pub(crate) fn bytes_limit(value: &Bound<'_, PyAny>, name: &str, maximum: usize) -> PyResult<usize> {
    let py = value.py();
    let count = if let Ok(text) = value.cast::<PyString>() {
        size::parse_size(text.to_str()?).map_err(|error| {
            crate::errors::builtin_format::<PyValueError>(py, format_args!("{name}: {error}"))
        })?
    } else {
        bounded_positive(value, name, || {
            crate::errors::builtin_format::<PyValueError>(py, format_args!("{name} is too large"))
        })?
    };
    if count == 0 || count > maximum {
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} must represent 1..={maximum} bytes"),
        ));
    }
    Ok(count)
}

pub(crate) fn key_error(py: Python<'_>, path: Option<&Path>, source: MaterialReadError) -> PyErr {
    material_read_error(py, "server_public_key", path, source)
}

fn material_read_error(
    py: Python<'_>,
    name: &str,
    path: Option<&Path>,
    source: MaterialReadError,
) -> PyErr {
    let primary = match source {
        MaterialReadError::Allocation(_) => return crate::errors::memory_error(py),
        MaterialReadError::Io(error) if error.kind() == std::io::ErrorKind::OutOfMemory => {
            return crate::errors::memory_error(py);
        }
        MaterialReadError::Io(error) => crate::errors::io_error(py, &error),
        error => crate::errors::builtin_format::<PyValueError>(py, format_args!("{name}: {error}")),
    };
    if let Some(path) = path {
        crate::errors::note_format(
            py,
            &primary,
            format_args!(
                "{name}: {}",
                crate::preview::path(path.to_str().unwrap_or("<non-Unicode path>"))
            ),
        );
    }
    primary
}

pub(crate) fn public_key(
    value: Option<&Bound<'_, PyAny>>,
) -> PyResult<Option<sqlaero_core::session::connect::PublicKeySource>> {
    use sqlaero_core::session::connect::PublicKeySource;
    let Some(value) = value.filter(|value| !value.is_none()) else {
        return Ok(None);
    };
    let py = value.py();
    if let Ok(raw) = value.cast::<PyBytes>() {
        let raw = raw.as_bytes();
        if raw.len() > MATERIAL_LIMIT {
            return Err(key_error(py, None, MaterialReadError::Limit));
        }
        if raw.is_empty() {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "server_public_key must contain nonempty SPKI PEM bytes",
            ));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(raw.len())
            .map_err(|_| crate::errors::memory_error(py))?;
        bytes.extend_from_slice(raw);
        return Ok(Some(PublicKeySource::Pem(bytes)));
    }
    checked_path(value, "server_public_key")
        .map(PublicKeySource::Path)
        .map(Some)
}

/// Keep a checked string path or defer a path protocol call until all fields pass.
fn material_path<'a, 'py>(
    value: Option<&'a Bound<'py, PyAny>>,
    name: &'static str,
) -> PyResult<impl FnOnce() -> PyResult<Option<PathBuf>> + use<'a, 'py>> {
    let deferred = value.filter(|v| !v.is_none() && !v.is_instance_of::<PyString>());
    let ready = if let Some(value) = deferred {
        check_path(value, name)?;
        None
    } else {
        optional_path(value, name)?
    };
    Ok(move || match deferred {
        Some(value) => checked_path(value, name).map(Some),
        None => Ok(ready),
    })
}

/// Protect secret text only where Unicode errors come from native extraction.
pub(crate) fn secret_utf8<T>(py: Python<'_>, name: &str, result: PyResult<T>) -> PyResult<T> {
    result.map_err(|error| secret_encoding_error(py, name, error))
}

pub(crate) fn secret_encoding_error(py: Python<'_>, name: &str, error: PyErr) -> PyErr {
    if error.is_instance_of::<PyUnicodeEncodeError>(py) {
        // UnicodeEncodeError owns the original string. Do not retain it as
        // a cause: even its repr/args would expose the secret input.
        crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} must contain valid UTF-8 text"),
        )
    } else {
        error
    }
}

fn pem_data(value: Option<&Bound<'_, PyAny>>, name: &str) -> PyResult<Option<Zeroizing<Vec<u8>>>> {
    let Some(value) = value.filter(|value| !value.is_none()) else {
        return Ok(None);
    };
    let py = value.py();
    let maximum = if name == "ca_data" {
        CA_LIMIT
    } else {
        MATERIAL_LIMIT
    };
    let limit = || material_read_error(py, name, None, MaterialReadError::Limit);
    let raw = if let Ok(value) = value.cast::<PyBytes>() {
        value.as_bytes()
    } else if let Ok(value) = value.cast::<PyString>() {
        if py_util::unicode_length(value)? > maximum {
            return Err(limit());
        }
        secret_utf8(py, name, value.to_str())?.as_bytes()
    } else {
        return Err(crate::errors::builtin_format::<PyTypeError>(
            py,
            format_args!("{name} must be str, bytes or None"),
        ));
    };
    if raw.len() > maximum {
        return Err(limit());
    }
    if raw.is_empty() {
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} must contain nonempty PEM material"),
        ));
    }
    let mut owned = Zeroizing::new(Vec::new());
    owned
        .try_reserve_exact(raw.len())
        .map_err(|_| crate::errors::memory_error(py))?;
    owned.extend_from_slice(raw);
    Ok(Some(owned))
}

fn tls_material_error(py: Python<'_>, name: &str, error: tls::MaterialError) -> PyErr {
    match error {
        tls::MaterialError::Allocation(_) => crate::errors::memory_error(py),
        error => crate::errors::builtin_format::<PyValueError>(py, format_args!("{name}: {error}")),
    }
}
pub(crate) fn tls_config_error(py: Python<'_>, error: tls::ConfigError) -> PyErr {
    match error {
        tls::ConfigError::Allocation(_) => crate::errors::memory_error(py),
        error => crate::errors::builtin_format::<PyValueError>(py, format_args!("{error}")),
    }
}
fn tls_directory_error(py: Python<'_>, error: tls::materials::DirectoryError<'_>) -> PyErr {
    use tls::materials::DirectoryError;
    match error {
        DirectoryError::Allocation(_) => crate::errors::memory_error(py),
        DirectoryError::Io { path, source } => {
            if source.kind() == std::io::ErrorKind::OutOfMemory {
                return crate::errors::memory_error(py);
            }
            let primary = crate::errors::io_error(py, &source);
            crate::errors::note_format(
                py,
                &primary,
                format_args!(
                    "ca_dir member {}",
                    crate::preview::path(path.to_str().unwrap_or("<non-Unicode path>"))
                ),
            );
            primary
        }
        DirectoryError::Material {
            source: tls::MaterialError::Allocation(_),
            ..
        }
        | DirectoryError::Trust {
            source: tls::ConfigError::Allocation(_),
            ..
        } => crate::errors::memory_error(py),
        error => crate::errors::builtin_format::<PyValueError>(py, format_args!("{error}")),
    }
}
struct Material {
    bytes: Zeroizing<Vec<u8>>,
    path: Option<PathBuf>,
    name: &'static str,
}
impl Material {
    fn failure(&self, py: Python<'_>, error: PyErr) -> PyErr {
        match &self.path {
            Some(path) => crate::errors::note_format(
                py,
                &error,
                format_args!(
                    "while preparing {} from {}",
                    self.name,
                    crate::preview::path(path.to_str().unwrap_or("<non-Unicode path>"))
                ),
            ),
            None => crate::errors::note_format(
                py,
                &error,
                format_args!("while preparing {}", self.name),
            ),
        }
        error
    }
}

fn material_bytes(
    py: Python<'_>,
    path: Option<PathBuf>,
    data: Option<Zeroizing<Vec<u8>>>,
    name: &'static str,
) -> PyResult<Option<Material>> {
    match path {
        Some(path) => {
            let maximum = if name == "ca_file" {
                CA_LIMIT
            } else {
                MATERIAL_LIMIT
            };
            let bytes = py
                .detach(|| tls::materials::regular_file(&path, maximum))
                .map_err(|source| material_read_error(py, name, Some(&path), source))?;
            Ok(Some(Material {
                bytes: Zeroizing::new(bytes),
                path: Some(path),
                name,
            }))
        }
        None => Ok(data.map(|bytes| Material {
            bytes,
            path: None,
            name,
        })),
    }
}

/// Immutable TLS configuration. Explicit PEM material is read and validated
/// once at construction, and native contexts are shared across connections.
#[pyclass(frozen, name = "SSL", module = "sqlaero")]
pub(crate) struct Ssl {
    pub(crate) policy: Arc<TlsPolicy>,
    minimum_value: OnceLock<Py<PyString>>,
    maximum_value: OnceLock<Py<PyString>>,
}

pub(crate) fn endpoint_error(py: Python<'_>, error: TlsEndpointError) -> PyErr {
    match error {
        TlsEndpointError::Config(error) => tls_config_error(py, error),
        TlsEndpointError::Allocation(_) => crate::errors::memory_error(py),
        TlsEndpointError::Invalid(message) => {
            crate::errors::builtin_message::<PyValueError>(py, message)
        }
    }
}

impl Ssl {
    pub(crate) fn from_policy(policy: Arc<TlsPolicy>) -> Self {
        Self {
            policy,
            minimum_value: OnceLock::new(),
            maximum_value: OnceLock::new(),
        }
    }
    fn version_value<'py>(&self, py: Python<'py>, maximum: bool) -> PyResult<Bound<'py, PyAny>> {
        let (version, cache) = if maximum {
            (self.policy.versions().1, &self.maximum_value)
        } else {
            (Some(self.policy.versions().0), &self.minimum_value)
        };
        let Some(version) = version else {
            return Ok(py.None().into_bound(py));
        };
        let value = py_util::once_try_init(cache, || {
            PyString::from_bytes(py, version.as_str().as_bytes()).map(Bound::unbind)
        })?;
        Ok(value.clone_ref(py).into_bound(py).into_any())
    }
}
#[pymethods]
impl Ssl {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "SSL objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    /// Prepare immutable TLS policy and PEM materials. All options are keyword
    /// only. mode=None uses VERIFY_IDENTITY for TCP and DISABLED for Unix.
    /// Paths accept str or os.PathLike, without expansion or canonicalization.
    /// Explicit CA roots replace system trust unless ca_mode="append".
    /// ca_file/ca_dir/ca_data are exclusive; each cert/key source is exclusive.
    /// PEM data accepts str or bytes. min/max_tls_version bound TLS 1.2/1.3.
    /// CA directories select direct pem/crt/cer members without recursion.
    /// No password or key is retained
    /// as a Python object, exposed by a property, or included in repr/errors.
    #[new]
    #[pyo3(signature=(*, mode=None, min_tls_version=None, max_tls_version=None, ca_file=None, ca_dir=None, ca_data=None, ca_mode=None, cert_file=None, cert_data=None, key_file=None, key_data=None, key_password=None, server_name=None))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the final SSL constructor has explicit independent keyword options"
    )]
    fn new(
        py: Python<'_>,
        mode: Option<&Bound<'_, PyAny>>,
        min_tls_version: Option<&Bound<'_, PyAny>>,
        max_tls_version: Option<&Bound<'_, PyAny>>,
        ca_file: Option<&Bound<'_, PyAny>>,
        ca_dir: Option<&Bound<'_, PyAny>>,
        ca_data: Option<&Bound<'_, PyAny>>,
        ca_mode: Option<&Bound<'_, PyAny>>,
        cert_file: Option<&Bound<'_, PyAny>>,
        cert_data: Option<&Bound<'_, PyAny>>,
        key_file: Option<&Bound<'_, PyAny>>,
        key_data: Option<&Bound<'_, PyAny>>,
        key_password: Option<&Bound<'_, PyAny>>,
        server_name: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let mode = mode
            .filter(|value| !value.is_none())
            .map(|value| exact_token(value, "mode"))
            .transpose()?
            .map(|value| value.parse::<Mode>())
            .transpose()
            .map_err(|error| {
                crate::errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
            })?;
        let parse_version =
            |value: Option<&Bound<'_, PyAny>>, name: &str| -> PyResult<Option<Version>> {
                value
                    .filter(|value| !value.is_none())
                    .map(|value| exact_token(value, name))
                    .transpose()?
                    .map(|value| {
                        value.parse::<Version>().map_err(|error| {
                            crate::errors::builtin_format::<PyValueError>(
                                py,
                                format_args!("{name}={}: {error}", crate::preview::text(value)),
                            )
                        })
                    })
                    .transpose()
            };
        let minimum = parse_version(min_tls_version, "min_tls_version")?.unwrap_or_default();
        let maximum = parse_version(max_tls_version, "max_tls_version")?;
        let present = |value: Option<&Bound<'_, PyAny>>| value.is_some_and(|v| !v.is_none());
        let has_ca_file = present(ca_file);
        let ca_file = material_path(ca_file, "ca_file")?;
        let has_ca_dir = present(ca_dir);
        let ca_dir = material_path(ca_dir, "ca_dir")?;
        let ca_data = pem_data(ca_data, "ca_data")?;
        let ca_mode = ca_mode
            .filter(|value| !value.is_none())
            .map(|value| exact_token(value, "ca_mode"))
            .transpose()?
            .map(|value| {
                value.parse::<tls::CaMode>().map_err(|error| {
                    crate::errors::builtin_format::<PyValueError>(
                        py,
                        format_args!("ca_mode={}: {error}", crate::preview::text(value)),
                    )
                })
            })
            .transpose()?
            .unwrap_or_default();

        let has_cert_file = present(cert_file);
        let cert_file = material_path(cert_file, "cert_file")?;
        let cert_data = pem_data(cert_data, "cert_data")?;
        let has_key_file = present(key_file);
        let key_file = material_path(key_file, "key_file")?;
        let key_data = pem_data(key_data, "key_data")?;
        let password = secret_utf8(
            py,
            "key_password",
            optional_text(key_password, "key_password", false),
        )?
        .map(|value| Zeroizing::new(value.into_bytes()));
        let name = optional_text(server_name, "server_name", false)?
            .map(ServerName::try_from)
            .transpose()
            .map_err(|_| crate::errors::builtin_message::<PyValueError>(
                py, "server_name must be a valid DNS name or IP without URL, port, path or wildcard",
            ))?;

        // No user protocol or file access until all combinations are valid.
        tls::validate_range(minimum, maximum).map_err(|error| {
            crate::errors::builtin_format::<PyValueError>(
                py,
                format_args!(
                    "min_tls_version={}, max_tls_version={}: {error}",
                    minimum.as_str(),
                    maximum.map_or("None", Version::as_str)
                ),
            )
        })?;
        let ca_count =
            usize::from(has_ca_file) + usize::from(has_ca_dir) + usize::from(ca_data.is_some());
        if ca_count > 1 {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "ca_file, ca_dir and ca_data are mutually exclusive",
            ));
        }
        if has_cert_file && cert_data.is_some() {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "cert_file and cert_data are mutually exclusive",
            ));
        }
        if has_key_file && key_data.is_some() {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "key_file and key_data are mutually exclusive",
            ));
        }
        let cert_present = has_cert_file || cert_data.is_some();
        let key_present = has_key_file || key_data.is_some();
        if cert_present != key_present {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "client certificate (cert_file/cert_data) and private key (key_file/key_data) must be provided together",
            ));
        }
        if password.is_some() && !key_present {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "key_password requires key_file or key_data",
            ));
        }

        if let Some(mode) = mode {
            TlsPolicy::validate_explicit(mode, name.is_some(), ca_count > 0, cert_present)
                .map_err(|error| tls_config_error(py, error))?;
        }
        let ca_file = ca_file()?;
        let ca_dir = ca_dir()?;
        let cert_file = cert_file()?;
        let key_file = key_file()?;
        let cert_name = if has_cert_file {
            "cert_file"
        } else {
            "cert_data"
        };
        let key_name = if has_key_file { "key_file" } else { "key_data" };
        let roots = if let Some(path) = ca_dir {
            Some(
                py.detach(|| tls::materials::prepare_directory_roots(&path))
                    .map_err(|error| tls_directory_error(py, error))?,
            )
        } else {
            let source_name = if ca_file.is_some() {
                "ca_file"
            } else {
                "ca_data"
            };
            material_bytes(py, ca_file, ca_data, source_name)?
                .map(|material| {
                    let roots = tls::ca_certificates(&material.bytes).map_err(|error| {
                        material.failure(py, tls_material_error(py, material.name, error))
                    })?;
                    py.detach(|| tls::materials::prepare_roots(roots))
                        .map_err(|error| material.failure(py, tls_config_error(py, error)))
                })
                .transpose()?
        };
        let certificate = material_bytes(py, cert_file, cert_data, cert_name)?;
        let key = material_bytes(py, key_file, key_data, key_name)?;
        let identity = match (certificate, key) {
            (Some(certificate), Some(key)) => {
                let chain = tls::certificates(&certificate.bytes).map_err(|error| {
                    certificate.failure(py, tls_material_error(py, certificate.name, error))
                })?;
                let parsed_key = py
                    .detach(|| tls::private_key(&key.bytes, password.as_deref().map(Vec::as_slice)))
                    .map_err(|error| key.failure(py, tls_material_error(py, key.name, error)))?;
                Some(
                    tls::signing_identity(chain, parsed_key, &tls::provider()).map_err(
                        |error| {
                            certificate.failure(
                                py,
                                key.failure(
                                    py,
                                    tls_material_error(py, "client certificate/private key", error),
                                ),
                            )
                        },
                    )?,
                )
            }
            (None, None) => None,
            _ => {
                return Err(crate::errors::builtin_message::<PyValueError>(
                    py,
                    "client identity sources are incomplete",
                ));
            }
        };
        let policy = TlsPolicy::new(mode, minimum, maximum, ca_mode, roots, identity, name)
            .map_err(|e| tls_config_error(py, e))?;
        if mode.is_some() {
            py.detach(|| policy.prebuild())
                .map_err(|e| tls_config_error(py, e))?;
        }
        Ok(Self::from_policy(Arc::new(policy)))
    }
    /// The normalized configured minimum TLS version; limits apply only with TLS.
    #[getter]
    fn min_tls_version<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.version_value(py, false)
    }
    /// The extra configured maximum TLS version, or None; this is configuration.
    #[getter]
    fn max_tls_version<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.version_value(py, true)
    }
    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        let text: &[u8] = match self.policy.mode() {
            None => b"SSL(mode=AUTO)",
            Some(Mode::Disabled) => b"SSL(mode=DISABLED)",
            Some(Mode::Required) => b"SSL(mode=REQUIRED)",
            Some(Mode::VerifyCa) => b"SSL(mode=VERIFY_CA)",
            Some(Mode::VerifyIdentity) => b"SSL(mode=VERIFY_IDENTITY)",
        };
        PyString::from_bytes(py, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    #[test]
    fn wide_paths_preserve_pairs_and_isolated_surrogates() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            for prefix in 252..=258 {
                let mut points = vec![u32::from(b'a'); prefix];
                points.extend([0xd83d, 0xde00, 0xd800, 0x61, 0xdfff, 0x1f642]);
                let text = py_util::codepoints(py, &points)?;
                let mut expected = vec![u16::from(b'a'); prefix];
                expected.extend([0xd83d, 0xde00, 0xd800, 0x61, 0xdfff, 0xd83d, 0xde42]);
                let mut actual = Vec::new();
                windows_path(&text, |chunk| {
                    assert!(chunk.len() <= 256);
                    assert!(!chunk.ends_with(&[0xd83d]));
                    actual.extend_from_slice(chunk);
                    std::ffi::OsString::new()
                })?;
                assert_eq!(actual, expected);
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStrExt;
                    let path = path(text.as_any(), "path")?;
                    assert!(path.as_os_str().encode_wide().eq(expected));
                }
            }
            Ok(())
        })
    }

    #[test]
    fn wide_path_capacity_failure_is_memory_error() {
        Python::initialize();
        Python::attach(|py| {
            for length in [usize::MAX, usize::MAX / 4] {
                let error = wide_destination(py, length).unwrap_err();
                assert!(error.is_instance_of::<pyo3::exceptions::PyMemoryError>(py));
            }
        });
    }

    #[test]
    fn t8_concurrent_cold_ssl_preparation_returns_the_published_config() {
        Python::initialize();
        let roots = tls::ca_certificates(include_bytes!(
            "../../sqlaero-core/tests/fixtures/tls-diagnostics/anchors.pem"
        ))
        .unwrap();
        let ssl = Ssl::from_policy(Arc::new(
            TlsPolicy::new(
                None,
                Version::Tls12,
                None,
                tls::CaMode::Replace,
                Some(tls::materials::prepare_roots(roots).unwrap()),
                None,
                None,
            )
            .unwrap(),
        ));
        let start = Barrier::new(8);
        thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|index| {
                    let ssl = &ssl;
                    let start = &start;
                    scope.spawn(move || {
                        let host = format!("host{index}.example.invalid");
                        start.wait();
                        Python::attach(|py| {
                            let endpoint = sqlaero_core::session::connect::Endpoint::Tcp {
                                keepalive: Some(60),
                                host: host.clone(),
                                port: 3306,
                            };
                            let target = ssl.policy.validate_endpoint(&endpoint).unwrap().unwrap();
                            assert_eq!(target.name, ServerName::try_from(host).unwrap());
                            py.detach(|| ssl.policy.resolve_client_config(false))
                                .unwrap()
                                .unwrap()
                        })
                    })
                })
                .collect();
            // Core's concurrent_cold_build_is_unique also counts unpublished builds.
            let mut published = Vec::new();
            for worker in workers {
                let config = worker.join().unwrap();
                if !published.iter().any(|seen| Arc::ptr_eq(seen, &config)) {
                    published.push(config);
                }
            }
            assert_eq!(published.len(), 1);
        });
    }
}
