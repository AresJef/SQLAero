//! Native exception identity and immutable public constructor values.

use crate::providers::{self, ProviderError};
use crate::py_util;
use py_util::dict_new as dictionary;
use pyo3::exceptions::{PyException, PyRuntimeError, PyTypeError, PyWarning};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyInt, PyString, PyTuple, PyType};
use sqlaero_core::bind::template::TemplateError;
use sqlaero_core::error::{ClientErrorCode, ExceptionClass};
use sqlaero_core::protocol::framing::WireError;
use std::ffi::CStr;
use std::sync::Mutex;

mod diagnostics;
mod saved;
pub(crate) use diagnostics::ErrorInfo;
pub(crate) use saved::{SavedFailure, SavedFailureOwner, intrinsic_error_summary};
use saved::{intrinsic_argument_summary, native_summary, saved_summary};

pub(crate) fn template_error(py: Python<'_>, error: TemplateError) -> PyErr {
    match error {
        TemplateError::Wire(error) => wire(py, error),
        error => client_format(
            py,
            ClientErrorCode::TemplateBinding,
            format_args!("{error}"),
        ),
    }
}

/// Inspect a type namespace directly without metaclass attribute lookup.
pub(crate) fn declares_attribute(typ: &Bound<'_, PyType>, key: &str) -> PyResult<bool> {
    let namespace = pyo3::sync::critical_section::with_critical_section(typ.as_any(), || {
        diagnostics::type_dict(typ)
    })?;
    // A dict lookup could call __eq__ on a str subclass in the namespace.
    let found = std::cell::Cell::new(false);
    namespace.locked_for_each(|candidate, _| {
        if let Ok(name) = candidate.cast::<PyString>()
            && name.as_borrowed() == key
        {
            found.set(true);
        }
        Ok(())
    })?;
    Ok(found.get())
}

/// Read a named Python attribute without an infallible temporary name object.
pub(crate) fn attribute<'py>(
    value: &Bound<'py, PyAny>,
    name: &CStr,
) -> PyResult<Bound<'py, PyAny>> {
    // SAFETY: the attached call receives a live object and a terminated name.
    // CPython returns a new reference or its original attribute/allocation error.
    unsafe {
        Bound::from_owned_ptr_or_err(
            value.py(),
            pyo3::ffi::PyObject_GetAttrString(value.as_ptr(), name.as_ptr()),
        )
    }
}

/// Record an allocation failure without preparing a diagnostic message.
#[cold]
#[inline(never)]
pub(crate) fn memory_error(py: Python<'_>) -> PyErr {
    // SAFETY: the Python token proves this thread is attached. CPython records
    // its native MemoryError, which fetch consumes without String conversion.
    unsafe { pyo3::ffi::PyErr_NoMemory() };
    PyErr::fetch(py)
}

/// Preserve a native I/O failure's actual OS number at the Python boundary.
/// PyO3's single-message conversion loses errno; no synthetic errno is supplied
/// for errors which did not originate from an OS failure.
#[cold]
pub(crate) fn io_error(py: Python<'_>, source: &std::io::Error) -> PyErr {
    use pyo3::exceptions::PyOSError;
    if source.kind() == std::io::ErrorKind::OutOfMemory {
        return memory_error(py);
    }
    let create = || -> PyResult<PyErr> {
        let text = message(py, format_args!("{source}"))?;
        let text = PyString::from_bytes(py, text.as_bytes())?;
        let Some(code) = source.raw_os_error() else {
            return Ok(PyErr::from_value(
                py.get_type::<PyOSError>().call1((text,))?,
            ));
        };
        let code = py_util::int_i64(py, i64::from(code))?;
        #[cfg(windows)]
        let value =
            py.get_type::<PyOSError>()
                .call1((py_util::int_i64(py, 0)?, text, py.None(), code))?;
        #[cfg(not(windows))]
        let value = py.get_type::<PyOSError>().call1((code, text))?;
        Ok(PyErr::from_value(value))
    };
    create().unwrap_or_else(|error| error)
}

/// Prepare a built-in error message fallibly before returning across FFI.
/// The caller supplies a built-in exception type, never a user-defined class.
/// Native error restoration handles exception allocation with the prepared text.
pub(crate) fn builtin_error(typ: &Bound<'_, PyType>, message: &str) -> PyErr {
    match PyString::from_bytes(typ.py(), message.as_bytes()) {
        // An owned Python string needs no infallible Rust-string conversion in
        // lazy restoration; CPython retains its actual normalization failures.
        Ok(message) => PyErr::from_type(typ.clone(), message.unbind()),
        Err(error) => error,
    }
}

/// Prepare a built-in validation error before lazy FFI error restoration.
/// Reuse the caller's attachment token rather than attaching inside a native
/// state guard. E must be a built-in exception type.
#[cold]
#[inline(never)]
pub(crate) fn builtin_message<E: pyo3::PyTypeInfo>(
    py: Python<'_>,
    message: impl AsRef<str>,
) -> PyErr {
    builtin_error(&py.get_type::<E>(), message.as_ref())
}

/// Format an internal diagnostic through checked Rust capacity growth. Only
/// native scalar/string arguments belong here; this never invokes Python repr.
#[cold]
#[inline(never)]
pub(crate) fn message(py: Python<'_>, arguments: std::fmt::Arguments<'_>) -> PyResult<String> {
    struct Text(String);
    impl std::fmt::Write for Text {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0
                .try_reserve(text.len())
                .map_err(|_| std::fmt::Error)?;
            self.0.push_str(text);
            Ok(())
        }
    }
    let mut text = Text(String::new());
    std::fmt::write(&mut text, arguments).map_err(|_| memory_error(py))?;
    Ok(text.0)
}

/// Keep dynamic built-in diagnostics fallible before lazy FFI restoration.
#[cold]
pub(crate) fn builtin_format<E: pyo3::PyTypeInfo>(
    py: Python<'_>,
    arguments: std::fmt::Arguments<'_>,
) -> PyErr {
    match message(py, arguments) {
        Ok(message) => builtin_message::<E>(py, message),
        Err(error) => error,
    }
}

/// Optional location notes cannot replace the original exception if their
/// formatting or Python allocation fails.
#[cold]
pub(crate) fn note_format(py: Python<'_>, primary: &PyErr, arguments: std::fmt::Arguments<'_>) {
    if let Ok(message) = message(py, arguments) {
        note(py, primary, message);
    }
}

fn missing_result_class(py: Python<'_>) -> PyErr {
    client(
        py,
        ClientErrorCode::OutputUnsupported,
        "The selected output provider lacks its public result class",
    )
}

pub(crate) fn output_capability<T>(
    py: Python<'_>,
    result: Result<T, ProviderError>,
) -> PyResult<T> {
    result.map_err(|error| match error {
        ProviderError::Py(error) => error,
        ProviderError::MissingResultClass => missing_result_class(py),
        ProviderError::MissingCallable {
            package,
            requirement,
        } => client_format(
            py,
            ClientErrorCode::OutputUnsupported,
            format_args!("Output requires callable {package}.{requirement}"),
        ),
        ProviderError::VersionTooOld {
            package,
            minimum: (major, minor, micro),
        } => client_format(
            py,
            ClientErrorCode::OutputUnsupported,
            format_args!("Output requires {package} >= {major}.{minor}.{micro}"),
        ),
    })
}

pub(crate) fn numpy_vector_api(
    py: Python<'_>,
    context: &str,
) -> PyResult<providers::NumpyVectorApi> {
    providers::load_numpy_vector(py).map_err(|error| match error {
        ProviderError::Py(error) => error,
        ProviderError::MissingResultClass => missing_result_class(py),
        ProviderError::MissingCallable { .. } => client_format(
            py,
            ClientErrorCode::OutputUnsupported,
            format_args!("{context} requires NumPy with callable frombuffer and dtype APIs"),
        ),
        ProviderError::VersionTooOld {
            minimum: (major, minor, micro),
            ..
        } => client_format(
            py,
            ClientErrorCode::OutputUnsupported,
            format_args!("{context} requires NumPy >= {major}.{minor}.{micro}"),
        ),
    })
}

/// Import through CPython's fallible C boundary, without a Rust-name conversion.
pub(crate) fn module<'py>(py: Python<'py>, name: &CStr) -> PyResult<Bound<'py, PyModule>> {
    // SAFETY: the name is terminated and Python is attached. CPython owns the
    // import protocol and reports both import and allocation errors normally.
    unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyImport_ImportModule(name.as_ptr()))?
            .cast_into::<PyModule>()
            .map_err(Into::into)
    }
}

/// Prepare the shared driver-error keywords without unchecked conversions.
fn error_keywords(py: Python<'_>, code: u32, server: bool) -> PyResult<Bound<'_, PyDict>> {
    let keywords = dictionary(py)?;
    let code = py_util::int_u64(py, u64::from(code))?;
    keywords.set_item(PyString::from_bytes(py, b"code")?, code)?;
    keywords.set_item(
        PyString::from_bytes(py, b"is_server_error")?,
        py_util::bool_obj(py, server)?,
    )?;
    Ok(keywords)
}

pub(crate) use py_util::SignedInteger;

/// Render the exact decimal spelling, independent of Python's digit limit.
fn code_text(py: Python<'_>, code: &SignedInteger) -> PyResult<String> {
    let (negative, digits) = match code {
        SignedInteger::Small(value) => return message(py, format_args!("{value}")),
        SignedInteger::Large { negative, digits } => (*negative, digits),
    };
    // Each step multiplies the current decimal magnitude by 2^32 and adds
    // one input word. A base-10^9 chunk keeps intermediate arithmetic in u64.
    const BASE: u64 = 1_000_000_000;
    let mut chunks = Vec::<u32>::new();
    for (index, word) in digits.iter().copied().rev().enumerate() {
        if index % 64 == 0 {
            py.check_signals()?;
        }
        let mut carry = u64::from(word);
        for chunk in &mut chunks {
            carry += u64::from(*chunk) << 32;
            *chunk = (carry % BASE) as u32;
            carry /= BASE;
        }
        while carry != 0 {
            chunks.try_reserve(1).map_err(|_| memory_error(py))?;
            chunks.push((carry % BASE) as u32);
            carry /= BASE;
        }
    }
    let capacity = chunks
        .len()
        .checked_mul(9)
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| memory_error(py))?;
    let mut text = String::new();
    text.try_reserve_exact(capacity)
        .map_err(|_| memory_error(py))?;
    if negative {
        text.push('-');
    }
    if let Some(first) = chunks.pop() {
        let mut buffer = itoa::Buffer::new();
        text.push_str(buffer.format(first));
        for chunk in chunks.into_iter().rev() {
            let digits = buffer.format(chunk);
            text.push_str(&"000000000"[digits.len()..]);
            text.push_str(digits);
        }
    }
    Ok(text)
}

#[expect(
    clippy::disallowed_types,
    reason = "Each exception needs one interpreter-aware type cache shared with PyTypeInfo."
)]
mod exception_types {
    use super::*;
    use pyo3::sync::PyOnceLock;

    macro_rules! base {
        ($py:ident, SQLAeroError) => {
            crate::class_type::<SQLAeroError>($py)?
        };
        ($py:ident, PyWarning) => {
            &$py.get_type::<PyWarning>()
        };
        ($py:ident, $parent:ident) => {
            $parent::try_type($py)?
        };
    }

    macro_rules! exception {
        ($name:ident, $parent:ident, $doc:literal) => {
            #[repr(transparent)]
            #[doc = $doc]
            pub struct $name(PyAny);
            pyo3::impl_exception_boilerplate!($name);
            pyo3::pyobject_native_type_named!($name);

            impl $name {
                fn cache() -> &'static PyOnceLock<Py<PyType>> {
                    static TYPE: PyOnceLock<Py<PyType>> = PyOnceLock::new();
                    &TYPE
                }

                pub(super) fn try_type(py: Python<'_>) -> PyResult<&Bound<'_, PyType>> {
                    let cache = Self::cache();
                    if let Some(typ) = cache.get(py) {
                        return Ok(typ.bind(py));
                    }
                    // Construct outside the cache lock. Only publish a complete type.
                    let typ = PyErr::new_type(
                        py,
                        pyo3::ffi::c_str!(concat!("sqlaero.errors.", stringify!($name))),
                        Some(pyo3::ffi::c_str!($doc)),
                        Some(base!(py, $parent)),
                        None,
                    )?;
                    cache
                        .get_or_try_init(py, || Ok(typ))
                        .map(|typ| typ.bind(py))
                }
            }

            // SAFETY: the transparent wrapper has PyAny layout and the cache
            // retains the exact exception type for all subsequent lookups.
            unsafe impl pyo3::PyTypeInfo for $name {
                const NAME: &'static str = stringify!($name);
                const MODULE: Option<&'static str> = Some("sqlaero.errors");
                fn type_object_raw(py: Python<'_>) -> *mut pyo3::ffi::PyTypeObject {
                    // Embedded unit tests can use exceptions without importing the module.
                    #[cfg(test)]
                    Self::try_type(py).expect("initialize standalone test exception");
                    // PyTypeInfo cannot report errors. Production only reads the
                    // cache populated by fallible registration before publication.
                    Self::cache()
                        .get(py)
                        .expect("exception type initialized during registration")
                        .as_ptr()
                        .cast()
                }
            }
        };
    }

    exception!(
        InterfaceError,
        SQLAeroError,
        "Invalid client interface or session state."
    );
    exception!(
        InterfaceBusyError,
        InterfaceError,
        "A conflicting operation already owns this connection or cursor."
    );
    exception!(
        DatabaseError,
        SQLAeroError,
        "Base class for database and data-processing failures."
    );
    exception!(
        DataError,
        DatabaseError,
        "A supported value cannot be represented under the data contract."
    );
    exception!(
        OperationalError,
        DatabaseError,
        "A network, server availability or operational failure."
    );
    exception!(
        OperationalTimeoutError,
        OperationalError,
        "An actual connection, operation or network deadline expired."
    );
    exception!(
        IntegrityError,
        DatabaseError,
        "A database integrity constraint was violated."
    );
    exception!(
        InternalError,
        DatabaseError,
        "A reliably identified internal driver or server condition failed."
    );
    exception!(
        ProgrammingError,
        DatabaseError,
        "An invalid SQL command or programming contract was rejected."
    );
    exception!(
        NotSupportedError,
        DatabaseError,
        "An explicitly unsupported capability was requested."
    );
    exception!(
        SQLAeroWarning,
        PyWarning,
        "A SQLAero warning category, separate from SQLAeroError."
    );
}
pub(crate) use exception_types::*;

/// Construct a real driver exception with complete source metadata. User-made
/// exceptions retain the independent, optional constructor semantics below.
pub(crate) fn client(py: Python<'_>, code: ClientErrorCode, message: impl AsRef<str>) -> PyErr {
    client_checked(py, code, message).unwrap_or_else(|error| error)
}

pub(crate) fn client_checked(
    py: Python<'_>,
    code: ClientErrorCode,
    message: impl AsRef<str>,
) -> PyResult<PyErr> {
    let keywords = error_keywords(py, code as u32, false)?;
    let message = PyString::from_bytes(py, message.as_ref().as_bytes())?;
    let typ = exception_type(py, code.entry().class);
    let value = typ.call((message,), Some(&keywords))?;
    if !value.is_instance(&typ)? {
        return Err(builtin_message::<PyTypeError>(
            py,
            "driver exception constructor returned a different type",
        ));
    }
    Ok(PyErr::from_value(
        value.cast_into::<PyException>()?.into_any(),
    ))
}

pub(crate) fn context_error(
    py: Python<'_>,
    error: sqlaero_core::session::state::ContextError,
) -> PyErr {
    use sqlaero_core::session::state::ContextError;
    let code = match error {
        ContextError::SqlMode => ClientErrorCode::SessionState,
        ContextError::ClientCharset | ContextError::MetadataCharset => {
            ClientErrorCode::UnsupportedCharset
        }
    };
    client_format(py, code, format_args!("{error}"))
}

pub(crate) fn internal_state(py: Python<'_>, message: impl AsRef<str>) -> PyErr {
    client(py, ClientErrorCode::InternalState, message)
}

pub(crate) fn container_nesting(py: Python<'_>, message: impl AsRef<str>) -> PyErr {
    client(py, ClientErrorCode::ContainerNesting, message)
}

pub(crate) fn numeric_range(py: Python<'_>, message: impl AsRef<str>) -> PyErr {
    client(py, ClientErrorCode::NumericRange, message)
}

/// Format a required driver message with the shared fallible native writer.
#[cold]
pub(crate) fn client_format(
    py: Python<'_>,
    code: ClientErrorCode,
    arguments: std::fmt::Arguments<'_>,
) -> PyErr {
    client_format_checked(py, code, arguments).unwrap_or_else(|error| error)
}

pub(crate) fn client_format_checked(
    py: Python<'_>,
    code: ClientErrorCode,
    arguments: std::fmt::Arguments<'_>,
) -> PyResult<PyErr> {
    client_checked(py, code, message(py, arguments)?)
}

pub(crate) fn unicode_decode_error_checked(
    py: Python<'_>,
    data: &[u8],
    codec: sqlaero_core::charset::output::OutputCodec,
    start: usize,
    end: usize,
    reason: &[u8],
    control: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<PyErr> {
    let error = py
        .get_type::<pyo3::exceptions::PyUnicodeDecodeError>()
        .call1((
            PyString::from_bytes(py, codec.name().as_bytes())?,
            crate::py_util::bytes_bounded(py, data, control)?,
            crate::py_util::int_usize(py, start)?,
            crate::py_util::int_usize(py, end)?,
            PyString::from_bytes(py, reason)?,
        ))?;
    Ok(PyErr::from_value(error))
}

fn exception_type(py: Python<'_>, class: ExceptionClass) -> Bound<'_, PyType> {
    match class {
        ExceptionClass::Interface => py.get_type::<InterfaceError>(),
        ExceptionClass::InterfaceBusy => py.get_type::<InterfaceBusyError>(),
        ExceptionClass::Database => py.get_type::<DatabaseError>(),
        ExceptionClass::Data => py.get_type::<DataError>(),
        ExceptionClass::Operational => py.get_type::<OperationalError>(),
        ExceptionClass::OperationalTimeout => py.get_type::<OperationalTimeoutError>(),
        ExceptionClass::Integrity => py.get_type::<IntegrityError>(),
        ExceptionClass::Internal => py.get_type::<InternalError>(),
        ExceptionClass::Programming => py.get_type::<ProgrammingError>(),
        ExceptionClass::NotSupported => py.get_type::<NotSupportedError>(),
    }
}

/// Preserve an actual allocation failure; distinguish active resource bounds
/// from malformed wire data without parsing a human error string.
pub(crate) fn wire(py: Python<'_>, error: impl std::borrow::Borrow<WireError>) -> PyErr {
    let error = error.borrow();
    let mapped = map_wire(py, error);
    native(
        py,
        &mapped,
        error,
        "sqlaero_core::protocol::framing::WireError",
    );
    mapped
}

fn map_wire(py: Python<'_>, error: &WireError) -> PyErr {
    let code = match error {
        WireError::Allocation(_)
        | WireError::Memory(sqlaero_core::memory::MemoryError::Allocation(_)) => {
            return memory_error(py);
        }
        WireError::Io(error) | WireError::Decode(error)
            if error.kind() == std::io::ErrorKind::OutOfMemory =>
        {
            return memory_error(py);
        }
        WireError::Poisoned => ClientErrorCode::InternalState,
        WireError::Io(_) => ClientErrorCode::Transport,
        WireError::Limit { .. } | WireError::Memory(_) => ClientErrorCode::ResourceLimit,
        _ => ClientErrorCode::Protocol,
    };
    client_format(py, code, format_args!("{error}"))
}

/// Base exception for SQLAero client and server failures.
///
/// `message` is optional text. `code` is an optional arbitrary-size integer;
/// booleans are not codes. `is_server_error` is an optional exact bool. Manual
/// construction does not infer or validate a relationship between these values.
/// The values and `args` are read-only; Python's native exception chaining and
/// traceback mechanisms remain available.
#[pyclass(extends = PyException, subclass, module = "sqlaero.errors")]
pub(crate) struct SQLAeroError {
    message: Py<PyString>,
    code: Option<SignedInteger>,
    is_server_error: Option<bool>,
    args: Py<PyTuple>,
    // Ordinary access is attached and guards contain only native work and
    // increfs. Traversal takes this same lock without attaching, so never
    // detach or release a final Python reference while holding its guard.
    diagnostics: Mutex<diagnostics::State>,
}
impl SQLAeroError {
    fn diagnostic_oom(&self, py: Python<'_>) -> PyErr {
        #[cfg(test)]
        assert!(self.diagnostics.try_lock().is_ok());
        memory_error(py)
    }

    pub(crate) fn code(&self) -> Option<&SignedInteger> {
        self.code.as_ref()
    }
}

#[pymethods]
impl SQLAeroError {
    #[new]
    #[pyo3(signature = (*args, **kwargs))]
    #[pyo3(text_signature = "(message='', *, code=None, is_server_error=None)")]
    fn new(
        py: Python<'_>,
        args: &Bound<'_, PyTuple>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        if args.len() > 1 {
            return Err(crate::errors::builtin_message::<PyTypeError>(
                py,
                "expected at most one positional message",
            ));
        }
        let mut message = if args.is_empty() {
            None
        } else {
            Some(args.get_item(0)?)
        };
        let mut code = None;
        let mut source = None;
        if let Some(kwargs) = kwargs {
            for (key, value) in kwargs.iter() {
                match crate::config::kwarg_name(&key)? {
                    "message" => {
                        if message.is_some() {
                            return Err(crate::errors::builtin_message::<PyTypeError>(
                                py,
                                "message was provided twice",
                            ));
                        }
                        message = Some(value);
                    }
                    "code" => code = Some(value),
                    "is_server_error" => source = Some(value),
                    key => {
                        return Err(builtin_format::<PyTypeError>(
                            py,
                            format_args!(
                                "unexpected keyword argument '{}'",
                                crate::preview::text(key)
                            ),
                        ));
                    }
                }
            }
        }
        let provided = message.is_some();
        let message = match message {
            Some(value) => {
                value.cast::<PyString>().map_err(|_| {
                    crate::errors::builtin_message::<PyTypeError>(py, "message must be str")
                })?;
                py_util::unicode_from_object(&value)?
            }
            None => PyString::from_bytes(py, b"")?,
        };
        let code = if let Some(value) = code.filter(|value| !value.is_none()) {
            if !value.is_instance_of::<PyInt>() || value.is_instance_of::<PyBool>() {
                return Err(builtin_message::<PyTypeError>(
                    py,
                    "code must be int or None, not bool",
                ));
            }
            Some(SignedInteger::from_python(&value)?)
        } else {
            None
        };
        let source = if let Some(value) = source.filter(|value| !value.is_none()) {
            if !value.is_exact_instance_of::<PyBool>() {
                return Err(builtin_message::<PyTypeError>(
                    py,
                    "is_server_error must be bool or None",
                ));
            }
            Some(value.extract::<bool>()?)
        } else {
            None
        };
        // Normalize a str subclass to plain text: no user-owned objects are
        // retained in this immutable tuple, so it cannot introduce a GC cycle.
        let args = if provided {
            crate::py_util::tuple_from_ready(py, [message.clone().into_any()])?
        } else {
            PyTuple::empty(py)
        }
        .unbind();
        Ok(Self {
            message: message.unbind(),
            code,
            is_server_error: source,
            args,
            diagnostics: Mutex::new(diagnostics::State::default()),
        })
    }

    // BaseException.__init__ would reject our keyword-only metadata or rewrite
    // args. Validation and initialization are performed once by __new__.
    #[pyo3(signature = (*_args, **_kwargs))]
    fn __init__(&self, _args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>) {}

    /// Preserve immutable constructor state only, including the actual subclass.
    fn __reduce__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyTuple>> {
        let py = slf.py();
        let (args, code, server) = {
            let error = slf.borrow();
            (
                error.args(py).into_bound(py).into_any(),
                error.python_code(py)?,
                error.is_server_error,
            )
        };
        // Decimal text in protocols 0 and 1 can exceed Python's digit limit.
        let payload = if let Some(code) = code {
            let bits = py_util::int_bit_length_native(&code)?;
            let length = py_util::int_usize(py, bits / 8 + 1)?;
            let order = PyString::from_bytes(py, b"little")?;
            let options = dictionary(py)?;
            options.set_item(
                PyString::from_bytes(py, b"signed")?,
                py_util::bool_obj(py, true)?,
            )?;
            attribute(&code, c"to_bytes")?.call((length, order), Some(&options))?
        } else {
            py.None().into_bound(py)
        };
        let module = py.import(PyString::from_bytes(py, b"sqlaero._sqlaero")?)?;
        let cls = slf.get_type().into_any();
        let (restore, state) = if let Some(server) = server {
            let flag = py_util::bool_obj(py, server)?.into_any();
            (
                c"_restore_error",
                py_util::tuple_from_ready(py, [cls, args, payload, flag])?,
            )
        } else {
            // An omitted origin is distinct from both client and server errors.
            (
                c"_restore_unspecified_error",
                py_util::tuple_from_ready(py, [cls, args, payload])?,
            )
        };
        py_util::tuple_from_ready(py, [attribute(&module, restore)?, state.into_any()])
    }

    fn __reduce_ex__<'py>(
        slf: &Bound<'py, Self>,
        _protocol: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyTuple>> {
        Self::__reduce__(slf)
    }

    /// Return the original message, without a display prefix or server request.
    #[getter]
    fn message(&self, py: Python<'_>) -> Py<PyString> {
        self.message.clone_ref(py)
    }

    /// Return the declared integer code, or None when manually unspecified.
    #[getter(code)]
    fn python_code<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyInt>>> {
        self.code
            .as_ref()
            .map(|value| value.to_python(py))
            .transpose()
    }

    /// Return True for a direct server error, False for a client error, or None.
    #[getter]
    fn is_server_error(&self) -> Option<bool> {
        self.is_server_error
    }

    /// Return the immutable message-only exception arguments.
    #[getter]
    fn args(&self, py: Python<'_>) -> Py<PyTuple> {
        self.args.clone_ref(py)
    }

    /// Return an immutable diagnostic snapshot. Repeated reads reuse the cached
    /// snapshot while SQLAero has recorded no new diagnostic information. If a
    /// later handling stage records additional errors or relevant facts, the
    /// next read returns an updated snapshot. Previously returned snapshots
    /// remain unchanged. Reading this property sends no request to the server.
    #[getter]
    fn error_info(slf: &Bound<'_, Self>) -> PyResult<Py<ErrorInfo>> {
        let py = slf.py();
        let generation = {
            let value = slf.borrow();
            let state = value.diagnostics.lock().map_err(|poison| {
                drop(poison);
                crate::errors::builtin_message::<PyRuntimeError>(
                    py,
                    "error diagnostic ownership is unavailable",
                )
            })?;
            if let Some(cached) = &state.cached {
                return Ok(cached.clone_ref(py));
            }
            state.generation
        };
        let snapshot = diagnostics::capture(py, &PyErr::from_value(slf.clone().into_any()), None)?;
        let published = {
            let value = slf.borrow();
            let mut state = value.diagnostics.lock().map_err(|poison| {
                drop(poison);
                crate::errors::builtin_message::<PyRuntimeError>(
                    py,
                    "error diagnostic ownership is unavailable",
                )
            })?;
            if let Some(cached) = &state.cached {
                Some(cached.clone_ref(py))
            } else {
                if state.generation == generation {
                    state.cached = Some(snapshot.clone_ref(py));
                }
                None
            }
        };
        // An overlapping update may leave this completed snapshot uncached.
        // Never restore its older generation after that update retired it.
        Ok(published.unwrap_or(snapshot))
    }

    fn __traverse__(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.message)?;
        visit.call(&self.args)?;
        let state = self
            .diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.traverse(&visit)
    }
    fn __clear__(&mut self) {
        self.diagnostics
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn __str__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        native_display(
            self.message.bind(py),
            self.code.as_ref(),
            self.is_server_error,
        )
    }
}

/// Restore a declared client or server error without invoking subclass hooks.
#[pyfunction]
fn _restore_error<'py>(
    cls: &Bound<'py, PyAny>,
    args: &Bound<'py, PyAny>,
    code_payload: &Bound<'py, PyAny>,
    is_server_error: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !is_server_error.is_exact_instance_of::<PyBool>() {
        return Err(builtin_message::<PyTypeError>(
            cls.py(),
            "is_server_error must be bool",
        ));
    }
    restore_error(cls, args, code_payload, Some(is_server_error))
}

/// Restore a manually constructed exception with no declared origin.
#[pyfunction]
fn _restore_unspecified_error<'py>(
    cls: &Bound<'py, PyAny>,
    args: &Bound<'py, PyAny>,
    code_payload: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    restore_error(cls, args, code_payload, None)
}

fn restore_error<'py>(
    cls: &Bound<'py, PyAny>,
    args: &Bound<'py, PyAny>,
    code_payload: &Bound<'py, PyAny>,
    server: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = cls.py();
    let base = py_util::class_type::<SQLAeroError>(py)?;
    let invalid = |message: &'static str| builtin_message::<PyTypeError>(py, message);
    let typ = cls
        .cast::<PyType>()
        .map_err(|_| invalid("cls must be a type"))?;
    if !typ.is_subclass(base)? {
        return Err(invalid("cls must derive from SQLAeroError"));
    }
    let args = args
        .cast_exact::<PyTuple>()
        .map_err(|_| invalid("args must be an exact tuple"))?;
    if args.len() > 1 || (args.len() == 1 && !args.get_item(0)?.is_exact_instance_of::<PyString>())
    {
        return Err(invalid("expected zero arguments or one exact str"));
    }
    let kwargs = dictionary(py)?;
    if !code_payload.is_none() {
        let payload = code_payload
            .cast_exact::<PyBytes>()
            .map_err(|_| invalid("code payload must be exact bytes or None"))?;
        if payload.as_bytes().is_empty() {
            return Err(invalid("code payload cannot be empty"));
        }
        let code = py_util::int_signed_le_bytes(py, payload.as_bytes())?;
        kwargs.set_item(PyString::from_bytes(py, b"code")?, code)?;
    }
    if let Some(server) = server {
        kwargs.set_item(PyString::from_bytes(py, b"is_server_error")?, server)?;
    }
    let new = attribute(base, c"__new__")?;
    if args.is_empty() {
        new.call((cls,), Some(&kwargs))
    } else {
        new.call((cls, args.get_item(0)?), Some(&kwargs))
    }
}

fn native_label(
    body: &Bound<'_, PyString>,
    code: Option<&SignedInteger>,
    server: Option<bool>,
) -> PyResult<Option<(&'static str, &'static str)>> {
    let label = match server {
        Some(true) => "Server Error",
        Some(false) => "Client Error",
        None if code.is_some() => "Error",
        None => return Ok(None),
    };
    Ok(Some((label, if body.is_empty()? { "" } else { ": " })))
}

fn native_display<'py>(
    body: &Bound<'py, PyString>,
    code: Option<&SignedInteger>,
    is_server_error: Option<bool>,
) -> PyResult<Bound<'py, PyString>> {
    let py = body.py();
    let Some((label, separator)) = native_label(body, code, is_server_error)? else {
        return Ok(body.clone());
    };
    let prefix = match code {
        Some(code) => {
            let code = code_text(py, code)?;
            message(py, format_args!("{label} [{code}]{separator}"))?
        }
        None => message(py, format_args!("{label}{separator}"))?,
    };
    let prefix = PyString::from_bytes(py, prefix.as_bytes())?;
    // SAFETY: both attached operands are owned exact Unicode values. The
    // concatenation returns exact Unicode or NULL with the actual error.
    Ok(unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyUnicode_Concat(prefix.as_ptr(), body.as_ptr()),
        )?
        .cast_into_unchecked()
    })
}

/// Register all public native exceptions, immutable diagnostics and code enums.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    for function in [
        wrap_pyfunction!(_restore_error, module)?,
        wrap_pyfunction!(_restore_unspecified_error, module)?,
    ] {
        module.setattr(
            attribute(&function, c"__name__")?.cast::<PyString>()?,
            function,
        )?;
    }
    crate::register_class::<SQLAeroError>(module)?;
    crate::register_class::<ErrorInfo>(module)?;
    let py = module.py();
    crate::publish(
        module,
        "InterfaceError",
        InterfaceError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "InterfaceBusyError",
        InterfaceBusyError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "DatabaseError",
        DatabaseError::try_type(py)?.as_any(),
    )?;
    crate::publish(module, "DataError", DataError::try_type(py)?.as_any())?;
    crate::publish(
        module,
        "OperationalError",
        OperationalError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "OperationalTimeoutError",
        OperationalTimeoutError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "IntegrityError",
        IntegrityError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "InternalError",
        InternalError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "ProgrammingError",
        ProgrammingError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "NotSupportedError",
        NotSupportedError::try_type(py)?.as_any(),
    )?;
    crate::publish(
        module,
        "SQLAeroWarning",
        SQLAeroWarning::try_type(py)?.as_any(),
    )?;
    register_codes(module)
}

/// Map the actual native timeout category without parsing its display text.
pub(crate) fn timeout(
    py: Python<'_>,
    error: sqlaero_core::transport::deadline::TimeoutKind,
) -> PyErr {
    use sqlaero_core::transport::deadline::TimeoutKind;
    let code = match error {
        TimeoutKind::PoolAcquire => ClientErrorCode::PoolAcquireDeadline,
        TimeoutKind::Connect => ClientErrorCode::ConnectDeadline,
        TimeoutKind::Operation => ClientErrorCode::OperationDeadline,
        TimeoutKind::Read => ClientErrorCode::ReadDeadline,
        TimeoutKind::Write => ClientErrorCode::WriteDeadline,
    };
    client_format(py, code, format_args!("{error}"))
}
pub(crate) fn access(py: Python<'_>, error: sqlaero_core::session::shared::AccessError) -> PyErr {
    use sqlaero_core::session::shared::AccessError;
    match error {
        AccessError::Busy => {
            client_format(py, ClientErrorCode::InterfaceBusy, format_args!("{error}"))
        }
        AccessError::Closed => {
            client_format(py, ClientErrorCode::SessionState, format_args!("{error}"))
        }
        AccessError::Poisoned => {
            client_format(py, ClientErrorCode::InternalState, format_args!("{error}"))
        }
    }
}
pub(crate) fn channel(
    py: Python<'_>,
    error: impl std::borrow::Borrow<sqlaero_core::transport::channel::ChannelError>,
) -> PyErr {
    let error = error.borrow();
    let mapped = map_channel(py, error);
    native(
        py,
        &mapped,
        error,
        "sqlaero_core::transport::channel::ChannelError",
    );
    mapped
}

fn map_channel(py: Python<'_>, error: &sqlaero_core::transport::channel::ChannelError) -> PyErr {
    use sqlaero_core::transport::{channel::ChannelError, socket::TransportError};
    match error {
        ChannelError::Wire(error) => map_wire(py, error),
        ChannelError::Timeout(error) | ChannelError::Transport(TransportError::Timeout(error)) => {
            timeout(py, *error)
        }
        ChannelError::Transport(TransportError::Io(error))
            if error.kind() == std::io::ErrorKind::OutOfMemory =>
        {
            memory_error(py)
        }
        ChannelError::Transport(_) => {
            client_format(py, ClientErrorCode::Transport, format_args!("{error}"))
        }
        ChannelError::Tls(_) => client_format(py, ClientErrorCode::Tls, format_args!("{error}")),
    }
}
/// Preserve actual server code/state and decode the final Python error text
/// using the response's real encoding. Unknown encoding uses lossless byte
/// escapes rather than claiming UTF-8 or silently replacing data.
pub(crate) fn server(py: Python<'_>, code: u16, state: Option<[u8; 5]>, message: &[u8]) -> PyErr {
    server_with_codec(
        py,
        code,
        state,
        message,
        Some(sqlaero_core::charset::output::OutputCodec::for_collation(
            255,
        )),
    )
}
fn server_with_codec(
    py: Python<'_>,
    code: u16,
    state: Option<[u8; 5]>,
    message: &[u8],
    codec: Option<sqlaero_core::charset::output::OutputCodec>,
) -> PyErr {
    let typ = exception_type(py, sqlaero_core::error::catalog::classify(code, state));
    let keywords = match error_keywords(py, u32::from(code), true) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let mut raw_text = false;
    let message = match codec {
        Some(codec) => match crate::output::text(py, message, codec, false, None) {
            Ok(value) => value,
            // The server can truncate its own converted ERR text at a NUL
            // byte. Invalid diagnostic bytes must not replace its real error
            // class/code with an unrelated UnicodeDecodeError. Resource and
            // control exceptions still propagate unchanged.
            Err(error) if error.is_instance_of::<pyo3::exceptions::PyUnicodeDecodeError>(py) => {
                raw_text = true;
                match escaped_error_text(py, message) {
                    Ok(value) => value,
                    Err(error) => return error,
                }
            }
            Err(error) => return error,
        },
        None => {
            raw_text = true;
            // ASCII bytes are already a reversible representation; preserve
            // normal server punctuation instead of needlessly escaping it.
            if message.is_ascii() {
                match PyString::from_bytes(py, message) {
                    Ok(value) => value,
                    Err(error) => return error,
                }
            } else {
                match escaped_error_text(py, message) {
                    Ok(value) => value,
                    Err(error) => return error,
                }
            }
        }
    };
    match typ.call((message,), Some(&keywords)) {
        Ok(value) => {
            let error = PyErr::from_value(value);
            if raw_text {
                note(
                    py,
                    &error,
                    "MySQL ERR text has an unconfirmed encoding or invalid/incomplete byte sequence; message preserves the received bytes as ASCII with lossless byte escapes where needed.",
                );
            }
            if let Some(state) = state
                && let Ok(state) = escaped_ascii(py, &state)
            {
                note_format(py, &error, format_args!("MySQL SQLSTATE: {state}"));
            }
            error
        }
        Err(error) => error,
    }
}

fn escaped_error_text<'py>(py: Python<'py>, message: &[u8]) -> PyResult<Bound<'py, PyString>> {
    let escaped = escaped_ascii(py, message)?;
    PyString::from_bytes(py, escaped.as_bytes())
}

fn escaped_ascii(py: Python<'_>, bytes: &[u8]) -> PyResult<String> {
    let capacity = bytes.len().checked_mul(4).ok_or_else(|| memory_error(py))?;
    let mut escaped = String::new();
    escaped
        .try_reserve_exact(capacity)
        .map_err(|_| memory_error(py))?;
    for byte in bytes {
        escaped.extend(std::ascii::escape_default(*byte).map(char::from));
    }
    Ok(escaped)
}

pub(crate) fn query(py: Python<'_>, error: sqlaero_core::session::query::QueryError) -> PyErr {
    query_with_codec(
        py,
        error,
        Some(sqlaero_core::charset::output::OutputCodec::for_collation(
            255,
        )),
    )
}
pub(crate) fn query_with_codec(
    py: Python<'_>,
    error: impl std::borrow::Borrow<sqlaero_core::session::query::QueryError>,
    codec: Option<sqlaero_core::charset::output::OutputCodec>,
) -> PyErr {
    use sqlaero_core::{result::text::ResultError, session::query::QueryError};
    match error.borrow() {
        QueryError::Local(error) => {
            use sqlaero_core::protocol::local_infile::LocalError;
            let mapped = match error {
                LocalError::Wire(error) => map_wire(py, error),
                LocalError::Channel(error) => map_channel(py, error),
                LocalError::Source(error) => io_error(py, error),
            };
            native(
                py,
                &mapped,
                error,
                "sqlaero_core::protocol::local_infile::LocalError",
            );
            mapped
        }
        QueryError::Wire(error) | QueryError::Result(ResultError::Wire(error)) => wire(py, error),
        QueryError::Channel(error) => channel(py, error),
        QueryError::Result(ResultError::Memory(error)) | QueryError::Paused(error) => {
            crate::output::memory(py, error)
        }
        QueryError::Result(ResultError::Server(error)) => server_with_codec(
            py,
            error.error_code(),
            error.sql_state_ref().map(|state| state.as_bytes()),
            error.message_ref(),
            codec,
        ),
        error @ QueryError::Result(ResultError::Unsupported(_)) => client_format(
            py,
            ClientErrorCode::UnsupportedCapability,
            format_args!("{error}"),
        ),
    }
}
pub(crate) fn establish(
    py: Python<'_>,
    error: sqlaero_core::session::connect::ConnectError,
) -> PyErr {
    if let sqlaero_core::session::connect::ConnectError::PublicKey { path, source } = error {
        return crate::config::key_error(py, path.as_deref(), source);
    }
    let mapped = map_establish(py, &error);
    native(
        py,
        &mapped,
        &error,
        "sqlaero_core::session::connect::ConnectError",
    );
    mapped
}

fn map_establish(py: Python<'_>, error: &sqlaero_core::session::connect::ConnectError) -> PyErr {
    use sqlaero_core::{protocol::auth::AuthError, session::connect::ConnectError};
    match error {
        ConnectError::Wire(error) | ConnectError::Auth(AuthError::Wire(error)) => {
            map_wire(py, error)
        }
        ConnectError::Channel(error) => map_channel(py, error),
        ConnectError::Preparation(error) if error.kind() == std::io::ErrorKind::OutOfMemory => {
            memory_error(py)
        }
        ConnectError::TlsHandshake {
            minimum,
            maximum,
            source,
        } => {
            let primary = map_channel(py, source);
            if primary.is_instance_of::<SQLAeroError>(py) {
                note_format(
                    py,
                    &primary,
                    format_args!(
                        "allowed TLS range: {}..{}",
                        minimum.as_str(),
                        maximum.map_or(
                            "None (no extra maximum)",
                            sqlaero_core::transport::tls::Version::as_str
                        )
                    ),
                );
            }
            primary
        }
        ConnectError::Timeout(error) => timeout(py, *error),
        ConnectError::Auth(AuthError::Server(error)) => server(
            py,
            error.error_code(),
            error.sql_state_ref().map(|state| state.as_bytes()),
            error.message_ref(),
        ),
        ConnectError::Unsupported(_) | ConnectError::Auth(AuthError::UnsupportedPlugin(_)) => {
            client_format(
                py,
                ClientErrorCode::UnsupportedCapability,
                format_args!("{error}"),
            )
        }
        ConnectError::Auth(_) => {
            client_format(py, ClientErrorCode::Authentication, format_args!("{error}"))
        }
        _ => client_format(py, ClientErrorCode::Transport, format_args!("{error}")),
    }
}
pub(crate) fn initialize(
    py: Python<'_>,
    error: sqlaero_core::session::initialize::InitializeError,
) -> PyErr {
    use sqlaero_core::session::initialize::InitializeError;
    match error {
        InitializeError::Connect(error) => establish(py, error),
        InitializeError::Query(error) => query(py, error),
        InitializeError::Wire(error) => wire(py, error),
        error => client_format(py, ClientErrorCode::SessionState, format_args!("{error}")),
    }
}

/// Preserve the same primary exception while recording a real independent
/// cleanup failure. Ordinary Python exceptions receive a bounded note.
pub(crate) fn additional(py: Python<'_>, primary: &PyErr, secondary: PyErr, stage: &str) {
    // Non-returning cleanup paths cannot replace their owner's primary error.
    let _ = record_additional(py, primary, secondary, stage, true);
}

pub(crate) fn additional_checked(
    py: Python<'_>,
    primary: &PyErr,
    secondary: PyErr,
    stage: &str,
) -> PyResult<()> {
    record_additional(py, primary, secondary, stage, true)
}

pub(crate) fn record_additional(
    py: Python<'_>,
    primary: &PyErr,
    secondary: PyErr,
    stage: &str,
    default_note: bool,
) -> PyResult<()> {
    let library = primary.value(py).extract::<PyRef<'_, SQLAeroError>>().ok();
    let captured = library
        .as_ref()
        .map(|_| diagnostics::secondary(py, &secondary, stage))
        .transpose()?;
    if default_note {
        additional_note(py, primary, &secondary, captured.as_ref(), stage);
    }
    let (Some(error), Some(captured)) = (library, captured) else {
        return Ok(());
    };
    let mut state = error.diagnostics.lock().map_err(|poison| {
        drop(poison);
        builtin_message::<PyRuntimeError>(py, "error diagnostic ownership is unavailable")
    })?;
    if state.additional.try_reserve(1).is_err() {
        drop(state);
        return Err(memory_error(py));
    }
    state.additional.push(captured);
    let retired = state.invalidate();
    drop(state);
    drop(retired);
    Ok(())
}

fn additional_note(
    py: Python<'_>,
    primary: &PyErr,
    secondary: &PyErr,
    captured: Option<&Py<ErrorInfo>>,
    stage: &str,
) {
    let summary = || -> PyResult<Option<String>> {
        let value = secondary.value(py).as_any();
        if let Ok(error) = value.extract::<PyRef<'_, SQLAeroError>>() {
            return native_summary(py, &error).map(Some);
        }
        if let Some(info) = captured {
            return saved_summary(info.borrow(py).message.bind(py).as_any());
        }
        intrinsic_argument_summary(value)
    };
    if let Ok(Some(summary)) = summary() {
        note_format(
            py,
            primary,
            format_args!("Additional failure at {stage}: {summary}"),
        );
    } else {
        note_format(py, primary, format_args!("Additional failure at {stage}"));
    }
}

/// Record a real new fact without changing the primary object or older views.
pub(crate) fn note(py: Python<'_>, primary: &PyErr, message: impl AsRef<str>) {
    {
        let Ok(message) = PyString::from_bytes(py, message.as_ref().as_bytes()) else {
            return;
        };
        let Ok(method) = attribute(primary.value(py), c"add_note") else {
            return;
        };
        // SAFETY: Python is attached and both callable and argument stay owned
        // through the public call. Its result is a new reference or NULL with
        // the actual error; secondary note failures remain best effort.
        let result = unsafe {
            Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                pyo3::ffi::PyObject_CallOneArg(method.as_ptr(), message.as_ptr()),
            )
        };
        if result.is_err() {
            return;
        }
        // Drop the return value, method and message outside diagnostics locks;
        // an overridden method's returned object may run Python on final drop.
    }
    let Ok(error) = primary.value(py).extract::<PyRef<'_, SQLAeroError>>() else {
        return;
    };
    let retired = error
        .diagnostics
        .lock()
        .ok()
        .and_then(|mut state| state.invalidate());
    drop(retired);
}

/// Publish the operation boundary that actually owns this failure. This is
/// recorded only on failure and never parses a human message to infer state.
pub(crate) fn at(py: Python<'_>, primary: PyErr, stage: &'static str) -> PyErr {
    let retired = if let Ok(error) = primary.value(py).extract::<PyRef<'_, SQLAeroError>>()
        && let Ok(mut state) = error.diagnostics.lock()
        && state.stage != Some(stage)
    {
        state.stage = Some(stage);
        state.invalidate()
    } else {
        None
    };
    drop(retired);
    primary
}

/// Attach actual native source facts before consuming the native error value.
fn native(
    py: Python<'_>,
    primary: &PyErr,
    source: &(dyn std::error::Error + 'static),
    name: &'static str,
) {
    let Ok(error) = primary.value(py).extract::<PyRef<'_, SQLAeroError>>() else {
        return;
    };
    let Some(captured) = diagnostics::Native::capture(py, source, name) else {
        return;
    };
    let retired = if let Ok(mut state) = error.diagnostics.lock() {
        state.native = Some(captured);
        state.invalidate()
    } else {
        None
    };
    drop(retired);
}

/// Preserve one certificate-property failure through the shared native-source
/// diagnostics, without per-property exception types or cached Python errors.
pub(crate) fn tls_certificate<E: std::error::Error + 'static>(
    py: Python<'_>,
    certificate_index: usize,
    property: &'static str,
    source: &E,
) -> PyErr {
    let primary = client_format(
        py,
        ClientErrorCode::TlsCertificateContent,
        format_args!("Cannot read peer_certificates[{certificate_index}].{property}: {source}"),
    );
    native(py, &primary, source, std::any::type_name::<E>());
    at(py, primary, "tls_certificate_details")
}

/// Materialize standard IntEnum metadata once, from the same native registry
/// used for dispatch. No per-command enumeration or duplicate mapping occurs.
fn register_codes(module: &Bound<'_, PyModule>) -> PyResult<()> {
    use sqlaero_core::error::{CLIENT_CODES, catalog::SERVER_CODES};
    let py = module.py();
    let text = |name: &str| PyString::from_bytes(py, name.as_bytes());
    let factory = attribute(py.import(text("enum")?)?.as_any(), c"IntEnum")?;
    let doc = text("__doc__")?;
    let kwargs = py_util::dict_new(py)?;
    kwargs.set_item(text("module")?, text("sqlaero.errors")?)?;
    let client = py_util::dict_new(py)?;
    for entry in CLIENT_CODES {
        client.set_item(text(entry.name)?, py_util::int_u64(py, entry.code as u64)?)?;
    }
    let client = factory.call((text("SQLAeroErrorCode")?, client), Some(&kwargs))?;
    client.setattr(&doc,text("Registered SQLAero client-origin codes. Each member documents its exact exception class and meaning.")?)?;
    for entry in CLIENT_CODES {
        client
            .getattr(text(entry.name)?)?
            .setattr(&doc, text(entry.doc)?)?;
    }
    crate::publish(module, "SQLAeroErrorCode", &client)?;
    let server = py_util::dict_new(py)?;
    for entry in SERVER_CODES {
        for name in entry.names {
            server.set_item(text(name)?, py_util::int_u64(py, entry.code.into())?)?;
        }
    }
    let server = factory.call((text("MySQLErrorCode")?, server), Some(&kwargs))?;
    server.setattr(&doc,text("Known MySQL protocol ERR numbers. Warning/Note responses are not automatically raised; version aliases share their actual numeric identity.")?)?;
    for entry in SERVER_CODES {
        server
            .getattr(text(entry.names[0])?)?
            .setattr(&doc, text(entry.doc)?)?;
    }
    crate::publish(module, "MySQLErrorCode", &server)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io;

    #[test]
    fn output_capability_reports_callable_and_version_requirements() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let check = |failure, expected: &str| -> PyResult<()> {
                let error = output_capability::<()>(py, Err(failure)).unwrap_err();
                let value = error.value(py);
                assert!(value.get_type().is(py.get_type::<NotSupportedError>()));
                assert_eq!(value.getattr("code")?.extract::<u32>()?, 65556);
                assert!(!value.getattr("is_server_error")?.extract::<bool>()?);
                assert_eq!(value.getattr("message")?.extract::<String>()?, expected);
                Ok(())
            };
            check(
                ProviderError::MissingResultClass,
                "The selected output provider lacks its public result class",
            )?;
            for (package, requirement, expected) in [
                (
                    "numpy",
                    "frombuffer",
                    "Output requires callable numpy.frombuffer",
                ),
                ("numpy", "dtype", "Output requires callable numpy.dtype"),
                (
                    "pyarrow",
                    "RecordBatchReader",
                    "Output requires callable pyarrow.RecordBatchReader",
                ),
                (
                    "pyarrow",
                    "RecordBatchReader.from_stream",
                    "Output requires callable pyarrow.RecordBatchReader.from_stream",
                ),
                (
                    "pandas",
                    "ArrowDtype",
                    "Output requires callable pandas.ArrowDtype",
                ),
                (
                    "polars",
                    "DataFrame",
                    "Output requires callable polars.DataFrame",
                ),
            ] {
                check(
                    ProviderError::MissingCallable {
                        package,
                        requirement,
                    },
                    expected,
                )?;
            }
            for (package, minimum, expected) in [
                ("numpy", (2, 1, 0), "Output requires numpy >= 2.1.0"),
                ("pyarrow", (18, 0, 0), "Output requires pyarrow >= 18.0.0"),
                ("pandas", (2, 2, 3), "Output requires pandas >= 2.2.3"),
                ("polars", (1, 10, 0), "Output requires polars >= 1.10.0"),
            ] {
                check(ProviderError::VersionTooOld { package, minimum }, expected)?;
            }
            Ok(())
        })
    }

    #[test]
    fn output_capability_preserves_third_party_exception_identity() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let exception = py.get_type::<pyo3::exceptions::PyNotImplementedError>();
            for original in [
                exception.call1((("pyarrow", "RecordBatchReader"),))?,
                exception.call1((("numpy", ">=2.1.0"),))?,
                exception.call1(("pyarrow", "RecordBatchReader"))?,
                exception.call0()?,
            ] {
                let failure = ProviderError::Py(PyErr::from_value(original.clone()));
                let error = output_capability::<()>(py, Err(failure)).unwrap_err();
                assert!(error.value(py).is(&original));
            }
            Ok(())
        })
    }

    #[test]
    fn code_normalization_is_unique_and_exact_across_signed_boundaries() {
        Python::initialize();
        Python::attach(|py| {
            for (decimal, wide) in [
                ("0", false),
                ("-1", false),
                ("9223372036854775808", false),
                ("-9223372036854775808", false),
                ("18446744073709551616", false),
                ("-18446744073709551616", false),
                ("170141183460469231731687303715884105727", false),
                ("-170141183460469231731687303715884105728", false),
                ("170141183460469231731687303715884105728", true),
                ("-170141183460469231731687303715884105729", true),
                ("340282366920938463463374607431768211456", true),
                ("-340282366920938463463374607431768211456", true),
            ] {
                let original = py
                    .get_type::<PyInt>()
                    .call1((PyString::from_bytes(py, decimal.as_bytes()).unwrap(),))
                    .unwrap();
                let code = SignedInteger::from_python(&original).unwrap();
                assert_eq!(
                    matches!(code, SignedInteger::Large { .. }),
                    wide,
                    "{decimal}"
                );
                assert_eq!(code_text(py, &code).unwrap(), decimal);
                assert_eq!(code.try_clone(py).unwrap(), code);
                let exported = code.to_python(py).unwrap();
                assert!(exported.as_any().eq(&original).unwrap());
                assert_eq!(SignedInteger::from_python(exported.as_any()).unwrap(), code);
            }
        });
    }

    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    struct ScopedFailure;

    std::thread_local! {
        static REJECT_SIZE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    struct ResetRejection;
    impl Drop for ResetRejection {
        fn drop(&mut self) {
            REJECT_SIZE.set((0, 0));
        }
    }

    pub(crate) fn rejecting<T>(size: usize, action: impl FnOnce() -> T) -> (T, usize) {
        let _reset = ResetRejection;
        REJECT_SIZE.set((size, 0));
        let result = action();
        (result, REJECT_SIZE.get().1)
    }

    // SAFETY: all real allocations and deallocations use System with the
    // original layout. A test-local filter simulates allocation failure.
    unsafe impl GlobalAlloc for ScopedFailure {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let reject = REJECT_SIZE
                .try_with(|state| {
                    let (size, hits) = state.get();
                    if layout.size() == size {
                        state.set((size, hits.saturating_add(1)));
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if reject {
                return std::ptr::null_mut();
            }
            // SAFETY: caller supplied the valid allocation layout.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: ptr was allocated by System with this layout.
            unsafe { System.dealloc(ptr, layout) };
        }
    }

    #[global_allocator]
    static ALLOCATOR: ScopedFailure = ScopedFailure;

    #[test]
    fn diagnostic_copy_oom_releases_lock() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let error = PyErr::from_value(py.get_type::<SQLAeroError>().call1(("message",))?);
            let library = error.value(py).extract::<PyRef<'_, SQLAeroError>>()?;
            let native = |len, cause| diagnostics::Native {
                name: Some("io"),
                message: "x".repeat(len),
                os_errno: None,
                cause,
            };
            library.diagnostics.lock().unwrap().native =
                Some(native(739, Some(Box::new(native(433, None)))));
            let saved = SavedFailure::capture(py, &error)?;
            for size in [739, 433, std::mem::size_of::<diagnostics::Native>()] {
                let (capture, hits) = rejecting(size, || SavedFailure::capture(py, &error));
                assert_eq!(hits, 1);
                assert!(
                    capture
                        .err()
                        .unwrap()
                        .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
                );
                let (snapshot, hits) = rejecting(size, || diagnostics::capture(py, &error, None));
                assert_eq!(hits, 1);
                assert!(
                    snapshot
                        .err()
                        .unwrap()
                        .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
                );
                let (restored, hits) = rejecting(size, || saved.restore(py));
                assert_eq!(hits, 1);
                assert!(restored.is_instance_of::<pyo3::exceptions::PyMemoryError>(py));
            }
            diagnostics::capture(py, &error, None)?;
            assert!(saved.restore(py).is_instance_of::<SQLAeroError>(py));
            Ok(())
        })
    }

    #[test]
    fn wide_code_allocation_failure_preserves_memory_error_and_ownership() {
        Python::initialize();
        Python::attach(|py| {
            let mut bytes = [0; 513];
            bytes[512] = 1; // 4097 bits
            let original = py_util::int_signed_le_bytes(py, &bytes).unwrap();
            let kwargs = dictionary(py).unwrap();
            kwargs
                .set_item(PyString::from_bytes(py, b"code").unwrap(), &original)
                .unwrap();
            let message = PyString::from_bytes(py, b"wide").unwrap();
            let constructor = py.get_type::<SQLAeroError>();
            let construct = || constructor.call((&message,), Some(&kwargs));
            let (failed, hits) = rejecting(516, construct);
            assert_eq!(hits, 1);
            assert!(
                failed
                    .unwrap_err()
                    .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
            );

            // The previous num-bigint handoff repacked the 129 u32 digits
            // to 65 u64 digits. Denying that size must have no effect now.
            let (constructed, hits) = rejecting(520, construct);
            assert_eq!(hits, 0);
            for recovered in [constructed.unwrap(), construct().unwrap()] {
                assert!(
                    attribute(&recovered, c"code")
                        .unwrap()
                        .eq(&original)
                        .unwrap()
                );
            }
            let source = SignedInteger::from_python(original.as_any()).unwrap();
            let (failed_copy, hits) = rejecting(516, || source.try_clone(py));
            assert_eq!(hits, 1);
            assert!(
                failed_copy
                    .unwrap_err()
                    .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
            );
            assert_eq!(source.try_clone(py).unwrap(), source);
        });
    }

    #[test]
    fn raw_server_note_allocation_failures_preserve_the_primary() {
        #[pyfunction]
        fn raw_server_failure(py: Python<'_>) -> PyResult<()> {
            Err(server_with_codec(
                py,
                1146,
                None,
                b"raw server error \xff",
                None,
            ))
        }

        Python::initialize();
        Python::attach(|py| {
            let probe = PyModule::new(py, "raw_server_error_oom").unwrap();
            probe
                .add_function(pyo3::wrap_pyfunction!(raw_server_failure, &probe).unwrap())
                .unwrap();
            let globals = dictionary(py).unwrap();
            globals
                .set_item("fail", probe.getattr("raw_server_failure").unwrap())
                .unwrap();
            py.run(
                cr"
import _testcapi
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks

def check_uninjected():
    try:
        fail()
    except Exception as error:
        assert error.code == 1146 and error.message == r'raw server error \xff'
        assert any('unconfirmed encoding' in note for note in error.__notes__)
    else:
        raise AssertionError('the conversion must raise')

check_uninjected()
lost_notes = 0
memory_errors = 0
for offset in range(30):
    try:
        enable(offset, offset + 1)
        try:
            fail()
        finally:
            disable()
    except BaseException as error:
        if type(error) is MemoryError:
            memory_errors += 1
        else:
            assert error.code == 1146, (offset, type(error))
            assert error.is_server_error is True
            assert error.message == r'raw server error \xff'
            lost_notes += not getattr(error, '__notes__', ())
    else:
        raise AssertionError('the conversion must raise')
assert lost_notes > 0 and memory_errors > 0, (lost_notes, memory_errors)
check_uninjected()
",
                Some(&globals),
                None,
            )
            .unwrap();
        });
    }

    #[test]
    fn wire_out_of_memory_preserves_python_memory_error() {
        Python::initialize();
        Python::attach(|py| {
            use sqlaero_core::{
                protocol::local_infile::LocalError, session::connect::ConnectError,
                session::query::QueryError, transport::channel::ChannelError,
            };
            let allocation = || Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
            diagnostics::NATIVE_CAPTURES.with(|count| count.set(0));
            for error in [
                wire(py, WireError::Allocation(allocation())),
                wire(py, WireError::Io(io::ErrorKind::OutOfMemory.into())),
                wire(py, WireError::Decode(io::ErrorKind::OutOfMemory.into())),
                establish(
                    py,
                    ConnectError::Channel(ChannelError::Wire(WireError::Allocation(allocation()))),
                ),
                query(
                    py,
                    QueryError::Local(LocalError::Source(io::ErrorKind::OutOfMemory.into())),
                ),
            ] {
                assert!(error.is_instance_of::<pyo3::exceptions::PyMemoryError>(py));
            }
            let ordinary = query(
                py,
                QueryError::Local(LocalError::Source(io::ErrorKind::NotFound.into())),
            );
            assert!(ordinary.is_instance_of::<pyo3::exceptions::PyOSError>(py));
            diagnostics::NATIVE_CAPTURES.with(|count| assert_eq!(count.get(), 0));
            let nested = establish(
                py,
                ConnectError::Channel(ChannelError::Wire(WireError::Io(
                    io::ErrorKind::ConnectionReset.into(),
                ))),
            );
            assert!(nested.is_instance_of::<SQLAeroError>(py));
            diagnostics::NATIVE_CAPTURES.with(|count| assert_eq!(count.get(), 1));
        });
    }

    #[test]
    fn ordinary_primary_never_reads_secondary_relationships() {
        Python::initialize();
        Python::attach(|py| {
            let cases = PyModule::from_code(
                py,
                c"
reads = []
class Secondary(Exception):
    def __getattribute__(self, name):
        if name in ('__cause__', '__context__'):
            reads.append(name)
        return super().__getattribute__(name)

primary = ValueError('original')
secondary = Secondary('cleanup problem')
",
                c"<additional diagnostic test>",
                c"additional_diagnostic_test",
            )
            .unwrap();
            let primary_object = cases.getattr("primary").unwrap();
            let primary = PyErr::from_value(primary_object.clone());
            let secondary = || PyErr::from_value(cases.getattr("secondary").unwrap());
            additional(py, &primary, secondary(), "close");
            record_additional(py, &primary, secondary(), "release", false).unwrap();
            note(py, &primary, "release failed");
            assert!(
                cases
                    .getattr("reads")
                    .unwrap()
                    .cast_into::<pyo3::types::PyList>()
                    .unwrap()
                    .is_empty()
            );
            assert!(primary.value(py).is(&primary_object));
            let notes = primary_object
                .getattr("__notes__")
                .unwrap()
                .extract::<Vec<String>>()
                .unwrap();
            assert_eq!(
                notes,
                [
                    "Additional failure at close: 'cleanup problem'",
                    "release failed"
                ]
            );
        });
    }

    #[test]
    fn ordinary_wire_errors_keep_registered_client_diagnostics() {
        Python::initialize();
        Python::attach(|py| {
            for (source, expected) in [
                (WireError::Poisoned, ClientErrorCode::InternalState),
                (
                    WireError::Io(io::ErrorKind::ConnectionReset.into()),
                    ClientErrorCode::Transport,
                ),
                (
                    WireError::Decode(io::ErrorKind::InvalidData.into()),
                    ClientErrorCode::Protocol,
                ),
            ] {
                let error = wire(py, source);
                assert!(!error.is_instance_of::<pyo3::exceptions::PyMemoryError>(py));
                assert_eq!(
                    error
                        .value(py)
                        .getattr("code")
                        .unwrap()
                        .extract::<u32>()
                        .unwrap(),
                    expected as u32
                );
                assert!(
                    !error
                        .value(py)
                        .getattr("is_server_error")
                        .unwrap()
                        .extract::<bool>()
                        .unwrap()
                );
            }
        });
    }
    #[test]
    fn python_cause_precedes_native_source_and_preserves_root_metadata() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let error = wire(py, WireError::Io(std::io::Error::other("native source")));
            let value = error.value(py);
            let cause = py.get_type::<PyTypeError>().call1(("python source",))?;
            value.setattr("__cause__", cause)?;
            let info = value.getattr("error_info")?;
            assert!(!info.getattr("native_type")?.is_none());
            assert_eq!(
                info.getattr("cause")?
                    .getattr("message")?
                    .extract::<String>()?,
                "python source"
            );
            let raw = io_error(py, &std::io::Error::other("no errno"));
            assert_eq!(
                raw.value(py).getattr("args")?.extract::<(String,)>()?.0,
                "no errno"
            );
            Ok(())
        })
    }
}
