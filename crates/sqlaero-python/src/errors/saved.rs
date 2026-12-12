//! Retain bounded failure facts without holding live exceptions or frames.

use super::{
    SQLAeroError, SignedInteger, attribute, builtin_message, client_format, code_text, diagnostics,
    dictionary, memory_error, message, native_label,
};
use crate::py_util;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyTuple, PyType};
use sqlaero_core::error::ClientErrorCode;
use std::ffi::CStr;

/// A bounded, frame-free failure boundary owned only by the Python binding.
/// No exception instance, traceback, arbitrary arguments or custom state survive.
pub(crate) struct SavedFailure {
    typ: Option<Py<PyType>>,
    name: String,
    base: SavedBase,
    args: Py<PyTuple>,
    notes: Py<PyTuple>,
    code: Option<SignedInteger>,
    code_summary: Option<String>,
    server: Option<bool>,
    native: Option<diagnostics::Native>,
    stage: Option<&'static str>,
    summary: Option<String>,
    unavailable: Option<&'static str>,
}
#[derive(Clone, Copy)]
enum SavedBase {
    Library,
    Encode,
    Os,
    Exception,
}
impl SavedBase {
    fn typ(self, py: Python<'_>) -> Bound<'_, PyType> {
        match self {
            Self::Library => py.get_type::<SQLAeroError>(),
            Self::Encode => py.get_type::<pyo3::exceptions::PyUnicodeEncodeError>(),
            Self::Os => py.get_type::<pyo3::exceptions::PyOSError>(),
            Self::Exception => py.get_type::<pyo3::exceptions::PyBaseException>(),
        }
    }
}
/// Reuse the earlier retained-message limit for the whole copied text payload.
/// Four bytes per code point conservatively bounds native Unicode storage and
/// permits lone surrogates without creating an unbounded UTF-8 cache first.
const SAVED_FAILURE_TEXT_BYTES: usize = 4096;
fn saved_intrinsic<'py>(
    value: &Bound<'py, PyAny>,
    base: &Bound<'py, PyType>,
    name: &CStr,
) -> PyResult<Bound<'py, PyAny>> {
    let descriptor = attribute(base.as_any(), name)?;
    // SAFETY: the descriptor comes from a fixed trusted builtin base. Calling
    // its descriptor slot bypasses a user's __getattribute__ or field override.
    unsafe {
        let slot = pyo3::ffi::PyType_GetSlot(
            descriptor.get_type().as_type_ptr(),
            pyo3::ffi::Py_tp_descr_get,
        );
        if slot.is_null() {
            return Err(builtin_message::<PyRuntimeError>(
                value.py(),
                "intrinsic exception descriptor is unavailable",
            ));
        }
        let get: pyo3::ffi::descrgetfunc = std::mem::transmute(slot);
        Bound::from_owned_ptr_or_err(
            value.py(),
            get(
                descriptor.as_ptr(),
                value.as_ptr(),
                value.get_type().as_ptr(),
            ),
        )
    }
}
const SUMMARY_CHARACTERS: isize = 160;

fn unicode_preview<'py>(
    value: &Bound<'py, PyString>,
    limit: isize,
) -> PyResult<(Bound<'py, PyString>, bool)> {
    let py = value.py();
    // SAFETY: the attached Unicode source stays live during the bounded copy.
    unsafe {
        let length = pyo3::ffi::PyUnicode_GetLength(value.as_ptr());
        if length < 0 {
            return Err(PyErr::fetch(py));
        }
        let preview = Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyUnicode_Substring(value.as_ptr(), 0, length.min(limit)),
        )?
        .cast_into_unchecked();
        Ok((preview, length > limit))
    }
}

fn escaped_summary(value: &Bound<'_, PyString>, truncated: bool) -> PyResult<String> {
    let display = value.repr()?;
    message(
        value.py(),
        format_args!(
            "{}{}",
            display.to_str()?,
            if truncated {
                " [truncated original text]"
            } else {
                ""
            }
        ),
    )
}

pub(super) fn saved_summary(value: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    let Ok(value) = value.cast_exact::<PyString>() else {
        return Ok(None);
    };
    let (preview, truncated) = unicode_preview(value, SUMMARY_CHARACTERS)?;
    escaped_summary(&preview, truncated).map(Some)
}

pub(super) fn native_summary(py: Python<'_>, error: &SQLAeroError) -> PyResult<String> {
    let body = error.message.bind(py);
    let Some((label, separator)) = native_label(body, error.code.as_ref(), error.is_server_error)?
    else {
        let (preview, truncated) = unicode_preview(body, SUMMARY_CHARACTERS)?;
        return escaped_summary(&preview, truncated);
    };
    // Decimal conversion itself must be bounded. At 67 magnitude bytes
    // the exact code is at most 162 digits, even before display truncation.
    let prefix = match &error.code {
        Some(code) if code.magnitude_bytes() <= 67 => {
            let code = code_text(py, code)?;
            message(py, format_args!("{label} [{code}]{separator}"))?
        }
        Some(_) => message(
            py,
            format_args!("{label} [code too large to summarize]{separator}"),
        )?,
        None => message(py, format_args!("{label}{separator}"))?,
    };
    let limit = SUMMARY_CHARACTERS as usize;
    let remaining = limit.saturating_sub(prefix.len());
    let (body, truncated) = unicode_preview(body, remaining as isize)?;
    let prefix_text = PyString::from_bytes(py, &prefix.as_bytes()[..prefix.len().min(limit)])?;
    // SAFETY: both operands are attached exact Unicode, and their total
    // length is at most SUMMARY_CHARACTERS code points.
    let preview = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyUnicode_Concat(prefix_text.as_ptr(), body.as_ptr()),
        )?
        .cast_into_unchecked::<PyString>()
    };
    escaped_summary(&preview, truncated || prefix.len() > limit)
}

pub(super) fn intrinsic_argument_summary(value: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    let args = saved_intrinsic(
        value,
        &value.py().get_type::<pyo3::exceptions::PyBaseException>(),
        c"args",
    )?
    .cast_into::<PyTuple>()?;
    for argument in args.iter().take(5) {
        if let Some(text) = saved_summary(&argument)? {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

/// Summarize cleanup from the real type and intrinsic data without Python display hooks.
pub(crate) fn intrinsic_error_summary(py: Python<'_>, error: &PyErr) -> PyResult<String> {
    let value = error.value(py).as_any();
    let name = value.get_type().name()?;
    let (name, _) = unicode_preview(&name, SUMMARY_CHARACTERS)?;
    let detail = if let Ok(error) = value.extract::<PyRef<'_, SQLAeroError>>() {
        Some(native_summary(py, &error)?)
    } else {
        intrinsic_argument_summary(value)?
    };
    match detail {
        Some(detail) => message(py, format_args!("{}: {detail}", name.to_str()?)),
        None => message(py, format_args!("{}", name.repr()?.to_str()?)),
    }
}
fn text_cost(length: usize) -> usize {
    length.saturating_mul(4).saturating_add(16)
}

pub(super) fn saved_text<'py>(
    value: &Bound<'py, PyAny>,
    remaining: &mut usize,
) -> PyResult<Option<Bound<'py, PyString>>> {
    if !value.is_instance_of::<PyString>() {
        return Ok(None);
    }
    // SAFETY: checked Unicode object, attached thread; length does not allocate.
    let length = unsafe { pyo3::ffi::PyUnicode_GetLength(value.as_ptr()) };
    if length < 0 {
        return Err(PyErr::fetch(value.py()));
    }
    let size = text_cost(length as usize);
    if size > *remaining {
        return Ok(None);
    }
    *remaining -= size;
    // Explicitly copy bounded code points: a full-range Unicode_Substring can
    // return the source itself, which would retain an original input object.
    // SAFETY: Unicode input and checked bounded size. Both public constructors
    // copy their input; the temporary UCS4 allocation is freed on either exit.
    unsafe {
        let points = pyo3::ffi::PyUnicode_AsUCS4Copy(value.as_ptr());
        if points.is_null() {
            return Err(PyErr::fetch(value.py()));
        }
        let pointer = pyo3::ffi::PyUnicode_FromKindAndData(
            pyo3::ffi::PyUnicode_4BYTE_KIND as i32,
            points.cast(),
            length,
        );
        pyo3::ffi::PyMem_Free(points.cast());
        Bound::<PyAny>::from_owned_ptr_or_err(value.py(), pointer)?
    }
    .cast_into()
    .map(Some)
    .map_err(Into::into)
}
fn saved_native_fits(native: &diagnostics::Native, remaining: &mut usize) -> bool {
    let Some(required) = native
        .message
        .len()
        .checked_add(std::mem::size_of::<diagnostics::Native>())
    else {
        return false;
    };
    if required > *remaining {
        return false;
    }
    *remaining -= required;
    native
        .cause
        .as_deref()
        .is_none_or(|cause| saved_native_fits(cause, remaining))
}
impl SavedFailure {
    pub(crate) fn capture(py: Python<'_>, error: &PyErr) -> PyResult<Self> {
        let value = error.value(py).as_any();
        let typ = value.get_type();
        let mut remaining = SAVED_FAILURE_TEXT_BYTES;
        let name = typ.name()?;
        let name_size = text_cost(name.len()?);
        let name = if name_size <= remaining {
            remaining -= name_size;
            py_util::copy_str(py, name.to_str()?)?
        } else {
            message(
                py,
                format_args!("exception whose type name exceeds the retained diagnostic limit"),
            )?
        };
        let library = value.extract::<PyRef<'_, SQLAeroError>>().ok();
        let base = if library.is_some() {
            SavedBase::Library
        } else if error.is_instance_of::<pyo3::exceptions::PyUnicodeEncodeError>(py) {
            SavedBase::Encode
        } else if error.is_instance_of::<pyo3::exceptions::PyOSError>(py) {
            SavedBase::Os
        } else {
            SavedBase::Exception
        };
        let mut result = Self {
            typ: Some(typ.clone().unbind()),
            name,
            base,
            args: PyTuple::empty(py).unbind(),
            notes: PyTuple::empty(py).unbind(),
            code: None,
            code_summary: None,
            server: None,
            native: None,
            stage: None,
            summary: None,
            unavailable: None,
        };
        let intrinsic_args = if matches!(base, SavedBase::Exception | SavedBase::Os) {
            Some(
                saved_intrinsic(
                    value,
                    &py.get_type::<pyo3::exceptions::PyBaseException>(),
                    c"args",
                )?
                .cast_into::<PyTuple>()?,
            )
        } else {
            None
        };
        let summary = if let Some(error) = &library {
            saved_summary(error.message.bind(py).as_any())?
        } else if matches!(base, SavedBase::Encode) {
            let base = base.typ(py);
            let encoding = saved_summary(&saved_intrinsic(value, &base, c"encoding")?)?;
            let reason = saved_summary(&saved_intrinsic(value, &base, c"reason")?)?;
            let start: isize = saved_intrinsic(value, &base, c"start")?.extract()?;
            let end: isize = saved_intrinsic(value, &base, c"end")?.extract()?;
            Some(message(
                py,
                format_args!(
                    "encoding={}, start={start}, end={end}, reason={}",
                    encoding.as_deref().unwrap_or("not safely available"),
                    reason.as_deref().unwrap_or("not safely available")
                ),
            )?)
        } else if let Some(args) = &intrinsic_args {
            let mut summary = None;
            for (index, argument) in args.iter().take(SAVED_FAILURE_TEXT_BYTES).enumerate() {
                if let Some(text) = saved_summary(&argument)? {
                    summary = Some(if args.len() == 1 {
                        text
                    } else {
                        message(py, format_args!("text argument[{index}]={text}"))?
                    });
                    break;
                }
            }
            summary
        } else {
            None
        };
        if let Some(summary) = summary
            && summary.len() <= remaining
        {
            remaining -= summary.len();
            result.summary = Some(summary);
        }
        // Execution notes survive even when the payload cannot be rebuilt.
        // Only spend the remaining budget on reconstructible state.
        let (notes, complete) = diagnostics::retained_notes(value, &mut remaining)?;
        result.notes = notes.unbind();
        result.server = library.as_ref().and_then(|error| error.is_server_error);
        result.unavailable = if complete {
            result.retain_payload(
                value,
                library.as_deref(),
                intrinsic_args.as_ref(),
                remaining,
            )?
        } else {
            Some("not all original notes fit the bounded retained failure facts")
        };
        if result.unavailable.is_some() {
            let code = library.as_ref().and_then(|error| error.code.as_ref());
            if let Some(code) = code.filter(|code| code.magnitude_bytes() <= remaining) {
                result.code_summary = Some(code_text(py, code)?);
            }
            result.typ = None;
            result.args = PyTuple::empty(py).unbind();
        }
        Ok(result)
    }

    fn retain_payload(
        &mut self,
        value: &Bound<'_, PyAny>,
        library: Option<&SQLAeroError>,
        intrinsic_args: Option<&Bound<'_, PyTuple>>,
        mut remaining: usize,
    ) -> PyResult<Option<&'static str>> {
        let py = value.py();
        let typ = value.get_type();
        let base = self.base;
        // Dynamic exception state is not replayable data. The ordinary custom
        // subclass with inherited display and no extra instance state is safe.
        // SAFETY: a live BaseException owns CPython's intrinsic dictionary;
        // generic dictionary access bypasses user attribute overrides.
        let dictionary = unsafe {
            Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                pyo3::ffi::PyObject_GenericGetDict(value.as_ptr(), std::ptr::null_mut()),
            )?
        }
        .cast_into::<PyDict>()?;
        for (key, _) in dictionary.iter() {
            if key.extract::<&str>().ok() != Some("__notes__") {
                return Ok(Some(
                    "custom exception attributes cannot be safely reconstructed",
                ));
            }
        }
        let safe_type = base.typ(py);
        // SAFETY: both attached type objects remain owned. Fixed layout sizes
        // are immutable; extra C-extension/builtin fields cannot be initialized
        // safely by this selected base allocator and are never reconstructed.
        let same_layout = unsafe {
            (*typ.as_type_ptr()).tp_basicsize == (*safe_type.as_type_ptr()).tp_basicsize
                && (*typ.as_type_ptr()).tp_itemsize == (*safe_type.as_type_ptr()).tp_itemsize
        };
        if !same_layout {
            return Ok(Some(
                "additional native exception layout cannot be safely initialized by the retained base constructor",
            ));
        }
        if !attribute(typ.as_any(), c"__str__")?.is(attribute(safe_type.as_any(), c"__str__")?) {
            return Ok(Some(
                "custom exception display requires state that was not retained",
            ));
        }
        if !attribute(typ.as_any(), c"__getattribute__")?
            .is(attribute(safe_type.as_any(), c"__getattribute__")?)
        {
            return Ok(Some(
                "custom exception attribute access cannot be safely reconstructed",
            ));
        }
        match attribute(typ.as_any(), c"__del__") {
            Ok(_) => {
                return Ok(Some(
                    "custom exception finalization requires state that was not retained",
                ));
            }
            Err(error) if error.is_instance_of::<pyo3::exceptions::PyAttributeError>(py) => (),
            Err(error) => return Err(error),
        }
        if matches!(base, SavedBase::Encode) {
            for field in [c"encoding", c"object", c"start", c"end", c"reason"] {
                if !attribute(typ.as_any(), field)?.is(attribute(safe_type.as_any(), field)?) {
                    return Ok(Some(
                        "custom Unicode diagnostic descriptors cannot be safely copied",
                    ));
                }
            }
        }
        for ancestor in typ.mro().iter() {
            if ancestor.is(&safe_type) {
                break;
            }
            let dict = attribute(&ancestor, c"__dict__")?;
            let slots = PyString::from_bytes(py, b"__slots__")?;
            match dict.get_item(slots) {
                Ok(_) => {
                    return Ok(Some(
                        "custom exception slots cannot be safely reconstructed",
                    ));
                }
                Err(error) if error.is_instance_of::<pyo3::exceptions::PyKeyError>(py) => (),
                Err(error) => return Err(error),
            }
        }
        if matches!(base, SavedBase::Os)
            && (!saved_intrinsic(value, &safe_type, c"errno")?.is_none()
                || !saved_intrinsic(value, &safe_type, c"filename")?.is_none()
                || !saved_intrinsic(value, &safe_type, c"filename2")?.is_none())
        {
            return Ok(Some(
                "structured OS error fields require data beyond the retained scalar payload",
            ));
        }
        let mut argument = None;
        if let Some(args) = intrinsic_args {
            if args.len() == 1 {
                let text = args.get_item(0)?;
                if text.is_exact_instance_of::<PyString>() {
                    argument = Some(text);
                }
            }
            if !args.is_empty() && argument.is_none() {
                return Ok(Some(
                    "non-text exception arguments cannot be safely reconstructed without retaining original parameters",
                ));
            }
        }
        if !saved_intrinsic(
            value,
            &py.get_type::<pyo3::exceptions::PyBaseException>(),
            c"__cause__",
        )?
        .is_none()
            || !saved_intrinsic(
                value,
                &py.get_type::<pyo3::exceptions::PyBaseException>(),
                c"__context__",
            )?
            .is_none()
        {
            return Ok(Some(
                "external exception chains cannot be safely retained as bounded scalar failure facts",
            ));
        }
        if let Some(library) = library {
            if let Some(code) = &library.code {
                let bytes = code.magnitude_bytes();
                if bytes > remaining {
                    return Ok(Some(
                        "original error code exceeds the bounded retained failure facts",
                    ));
                }
                remaining -= bytes;
            }
            // SQLAeroError normalizes its message to exact Unicode at construction.
            // Preflight it before cloning native state under a single lock.
            let mut native_budget = remaining;
            if !library.args.bind(py).is_empty() {
                let text = library.message.bind(py);
                let size = text_cost(text.len()?);
                if size > native_budget {
                    return Ok(Some(
                        "original exception text exceeds the retained diagnostic limit",
                    ));
                }
                native_budget -= size;
                argument = Some(text.clone().into_any());
            }
            let state = library.diagnostics.lock().map_err(|_| {
                builtin_message::<PyRuntimeError>(py, "error diagnostic ownership is unavailable")
            })?;
            if !state.additional.is_empty() {
                return Ok(Some(
                    "additional exception graphs are outside the bounded retained failure facts",
                ));
            }
            self.stage = state.stage;
            if let Some(native) = &state.native {
                if !saved_native_fits(native, &mut native_budget) {
                    return Ok(Some(
                        "native cause text exceeds the retained diagnostic limit",
                    ));
                }
                self.native = Some(native.try_clone(py)?);
            }
            self.code = library
                .code
                .as_ref()
                .map(|code| code.try_clone(py))
                .transpose()?;
        }
        if matches!(base, SavedBase::Encode) {
            let mut arguments = Vec::new();
            arguments
                .try_reserve_exact(5)
                .map_err(|_| memory_error(py))?;
            for key in [c"encoding", c"object"] {
                let Some(text) = saved_text(&attribute(value, key)?, &mut remaining)? else {
                    return Ok(Some(
                        "Unicode diagnostic text exceeds the retained limit or is not safely copyable",
                    ));
                };
                arguments.push(text.into_any().unbind());
            }
            for key in [c"start", c"end"] {
                let number = attribute(value, key)?.extract::<isize>()?;
                arguments.push(py_util::int_isize(py, number)?.into_any().unbind());
            }
            let Some(reason) = saved_text(&attribute(value, c"reason")?, &mut remaining)? else {
                return Ok(Some("Unicode diagnostic reason exceeds the retained limit"));
            };
            arguments.push(reason.into_any().unbind());
            self.args = py_util::tuple_from_ready_vec(py, arguments)?.unbind();
        } else if let Some(text) = argument {
            let Some(text) = saved_text(&text, &mut remaining)? else {
                return Ok(Some(
                    "original exception text exceeds the retained diagnostic limit",
                ));
            };
            self.args = py_util::tuple_from_ready(py, [text.into_any()])?.unbind();
        }
        Ok(None)
    }

    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.typ)?;
        visit.call(&self.args)?;
        visit.call(&self.notes)
    }
    pub(crate) fn restore(&self, py: Python<'_>) -> PyErr {
        if let Some(reason) = self.unavailable {
            let (code_prefix, code, code_suffix) = match self.code_summary.as_deref() {
                Some(code) => ("Some(", code, ")"),
                None => ("", "None", ""),
            };
            let error = client_format(
                py,
                ClientErrorCode::SessionState,
                format_args!(
                    "The original {} failure cannot be reconstructed safely at this retained boundary: {reason}. Original reason summary: {}; original code={code_prefix}{code}{code_suffix}, is_server_error={:?}. The immediate original exception was preserved in full; this is a local diagnostic limitation, not a new database failure.",
                    self.name,
                    self.summary
                        .as_deref()
                        .unwrap_or("not safely available from intrinsic text diagnostics"),
                    self.server
                ),
            );
            return match self.restore_notes(py, error.value(py).as_any()) {
                Ok(()) => error,
                Err(resource) => resource,
            };
        }
        match self.rebuild(py) {
            Ok(value) => PyErr::from_value(value),
            Err(error) => error,
        }
    }
    fn restore_notes(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let source = self.notes.bind(py);
        if source.is_empty() {
            return Ok(());
        }
        // SAFETY: exact new list with a bounded tuple length. NULL is checked;
        // each successful SetItem steals only its own newly owned reference.
        let notes = unsafe {
            let list = Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                pyo3::ffi::PyList_New(source.len() as isize),
            )?;
            for (index, note) in source.iter().enumerate() {
                if pyo3::ffi::PyList_SetItem(list.as_ptr(), index as isize, note.into_ptr()) < 0 {
                    return Err(PyErr::fetch(py));
                }
            }
            list
        };
        // Bypass a custom __setattr__/__notes__ descriptor. Only the exception's
        // intrinsic dictionary is changed; arbitrary old attributes are absent.
        // SAFETY: this newly allocated BaseException owns the intrinsic dict;
        // the returned dictionary is a new reference or the real Python error.
        let dict = unsafe {
            Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                pyo3::ffi::PyObject_GenericGetDict(value.as_ptr(), std::ptr::null_mut()),
            )?
        }
        .cast_into::<PyDict>()?;
        dict.set_item(PyString::from_bytes(py, b"__notes__")?, notes)
    }
    fn rebuild<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let Some(typ) = &self.typ else {
            return Err(builtin_message::<PyRuntimeError>(
                py,
                "retained failure type is unavailable",
            ));
        };
        let base = self.base.typ(py);
        let args = self.args.bind(py);
        let keywords = dictionary(py)?;
        if matches!(self.base, SavedBase::Library) {
            if let Some(code) = &self.code {
                keywords.set_item(PyString::from_bytes(py, b"code")?, code.to_python(py)?)?;
            }
            if let Some(server) = self.server {
                keywords.set_item(
                    PyString::from_bytes(py, b"is_server_error")?,
                    py_util::bool_obj(py, server)?,
                )?;
            }
        }
        // SAFETY: these slots belong to the fixed trusted built-in/library base,
        // never the retained user's type. Both accept a true subtype and return
        // its fully allocated layout. No user __new__ or __init__ is dispatched.
        let value = unsafe {
            let slot = pyo3::ffi::PyType_GetSlot(base.as_type_ptr(), pyo3::ffi::Py_tp_new);
            if slot.is_null() {
                return Err(builtin_message::<PyRuntimeError>(
                    py,
                    "safe exception allocator is unavailable",
                ));
            }
            let create: pyo3::ffi::newfunc = std::mem::transmute(slot);
            let value = Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                create(typ.bind(py).as_type_ptr(), args.as_ptr(), keywords.as_ptr()),
            )?;
            if !matches!(self.base, SavedBase::Library) {
                let slot = pyo3::ffi::PyType_GetSlot(base.as_type_ptr(), pyo3::ffi::Py_tp_init);
                if !slot.is_null() {
                    let initialize: pyo3::ffi::initproc = std::mem::transmute(slot);
                    if initialize(value.as_ptr(), args.as_ptr(), keywords.as_ptr()) < 0 {
                        return Err(PyErr::fetch(py));
                    }
                }
            }
            value
        };
        self.restore_notes(py, &value)?;
        if let Ok(library) = value.extract::<PyRef<'_, SQLAeroError>>() {
            let mut state = library.diagnostics.lock().map_err(|_| {
                builtin_message::<PyRuntimeError>(
                    py,
                    "restored diagnostic ownership is unavailable",
                )
            })?;
            state.native = self
                .native
                .as_ref()
                .map(|native| native.try_clone(py))
                .transpose()?;
            state.stage = self.stage;
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_native_payload_cannot_displace_execution_notes() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let error = PyErr::from_value(py.get_type::<SQLAeroError>().call1(("failure",))?);
            let source = std::io::Error::other("x".repeat(3800));
            super::super::native(py, &error, &source, "io");
            let value = error.value(py);
            value.setattr("payload", 1)?;
            let note = "confirmed 1 commands, request 0, result set 1, transaction outcome unknown";
            value.call_method1("add_note", (note,))?;
            let saved = SavedFailure::capture(py, &error)?;
            assert_eq!(
                saved.unavailable,
                Some("custom exception attributes cannot be safely reconstructed")
            );
            assert!(saved.native.is_none());
            assert!(saved.args.bind(py).is_empty());
            let restored = saved.restore(py);
            assert_eq!(
                restored
                    .value(py)
                    .getattr("__notes__")?
                    .extract::<Vec<String>>()?,
                [note]
            );
            Ok(())
        })
    }
}
