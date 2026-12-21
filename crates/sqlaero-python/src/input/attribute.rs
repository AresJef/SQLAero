//! Retained public native descriptors, without tuple calls or private layouts.

use crate::control::{self, Checkpoint};
use crate::errors;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyType};
use std::ffi::CStr;

/// Read one actual Python instance-state entry at the boundary, never through
/// a source's replacement attribute hooks or a private provider C layout.
pub(crate) fn instance<'py>(
    value: &Bound<'py, PyAny>,
    name: &str,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    instance_entry(value, name, name, budget)
}

/// Reuse an owned canonical key without caching the mutable source dictionary
/// or its entry. Actual state and all callback checks are read every time.
pub(crate) fn instance_key<'py>(
    value: &Bound<'py, PyAny>,
    key: &Bound<'py, PyString>,
    label: &str,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    instance_entry(value, key, label, budget)
}

fn instance_entry<'py, K: IntoPyObject<'py>>(
    value: &Bound<'py, PyAny>,
    key: K,
    label: &str,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    let py = value.py();
    control::callback(py, Some(budget), || {
        instance_item(value, key)?.ok_or_else(|| {
            errors::builtin_format::<PyTypeError>(
                py,
                format_args!("supported source has no actual instance storage {label}"),
            )
        })
    })
}

/// Read a real instance entry with an owning lookup. The caller provides the
/// callback boundary since dictionary key equality can invoke Python.
pub(super) fn instance_item<'py, K: IntoPyObject<'py>>(
    value: &Bound<'py, PyAny>,
    key: K,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    instance_dict(value)?.cast_into::<PyDict>()?.get_item(key)
}

fn instance_dict<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    // SAFETY: the public getter returns an owning dictionary reference or its
    // actual exception, bypassing source hooks. NULL is the required context.
    unsafe {
        Bound::from_owned_ptr_or_err(
            value.py(),
            pyo3::ffi::PyObject_GenericGetDict(value.as_ptr(), std::ptr::null_mut()),
        )
    }
}

/// One canonical native get/set descriptor and its qualified receiver base.
/// A caller holding raw exports must separately establish that its specific
/// registered getter cannot call Python; descriptor identity alone is not that
/// guarantee. Ordinary protocol callers still use the shared Control wrapper.
pub(crate) struct GetSet {
    owner: Py<PyType>,
    descriptor: Py<PyAny>,
    get: pyo3::ffi::descrgetfunc,
}

impl GetSet {
    pub(in crate::input) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.owner)?;
        visit.call(&self.descriptor)?;
        Ok(())
    }

    pub(crate) fn new(
        owner: &Bound<'_, PyType>,
        name: &CStr,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Self> {
        let py = owner.py();
        let descriptor = control::callback(py, budget, || errors::attribute(owner.as_any(), name))?;
        let typ = descriptor.get_type();
        // SAFETY: only addresses are compared. This public built-in type is
        // interpreter-provided and is neither mutated nor privately inspected.
        let canonical = std::ptr::addr_of_mut!(pyo3::ffi::PyGetSetDescr_Type);
        if typ.as_ptr().cast::<pyo3::ffi::PyTypeObject>() != canonical {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "canonical source attribute must be a native get/set descriptor",
            ));
        }
        // SAFETY: this retained live descriptor type exposes the documented
        // tp_descr_get slot, whose public signature is descrgetfunc.
        let slot =
            unsafe { pyo3::ffi::PyType_GetSlot(typ.as_ptr().cast(), pyo3::ffi::Py_tp_descr_get) };
        if slot.is_null() {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "canonical native descriptor has no public getter slot",
            ));
        }
        // SAFETY: the non-null public tp_descr_get slot has this exact callback
        // signature. Descriptor and receiver base are both retained below.
        let get =
            unsafe { std::mem::transmute::<*mut std::ffi::c_void, pyo3::ffi::descrgetfunc>(slot) };
        Ok(Self {
            owner: owner.clone().unbind(),
            descriptor: descriptor.unbind(),
            get,
        })
    }

    pub(crate) fn clone_ref(&self, py: Python<'_>) -> Self {
        Self {
            owner: self.owner.clone_ref(py),
            descriptor: self.descriptor.clone_ref(py),
            get: self.get,
        }
    }

    pub(crate) fn get<'py>(&self, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = value.py();
        if !value.get_type().is(self.owner.bind(py))
            && !super::actual_instance(value, self.owner.bind(py))
        {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "native descriptor requires an actual supported receiver base",
            ));
        }
        // SAFETY: both descriptor and actual receiver are qualified and live.
        // The standard descriptor supplies a new reference or its original
        // exception. No source __getattribute__ or replacement property runs.
        unsafe {
            Bound::from_owned_ptr_or_err(
                py,
                (self.get)(
                    self.descriptor.bind(py).as_ptr(),
                    value.as_ptr(),
                    self.owner.bind(py).as_ptr(),
                ),
            )
        }
    }
}

/// A short canonical receiver header shares the actual Python instance state.
/// Native-backed providers never enter this object.__new__ route.
pub(crate) fn receiver_view<'py>(
    value: &Bound<'py, PyAny>,
    base: &Bound<'py, PyType>,
    object_new: &Bound<'py, PyAny>,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    if value.get_type().is(base) {
        return Ok(value.clone());
    }
    let py = value.py();
    control::callback(py, Some(budget), || {
        // object.__new__ refuses native bases requiring additional C
        // state. This route is only used for qualified Python-state provider
        // bases; native-backed arrays use retained public getters below.
        let view = object_new.call1((base,))?;
        // The exact receiver shares the source's actual state.
        let dictionary = instance_dict(value)?;
        let name = PyString::from_bytes(py, b"__dict__")?;
        // SAFETY: view is a fresh exact Python-state base receiver and
        // dictionary owns the original actual instance state. Use the public
        // generic attribute setter so its canonical __dict__ descriptor also
        // updates managed/inline attribute state. Replacing only the dict
        // pointer can leave stale attribute reads on CPython 3.13. This does
        // not dispatch the source subclass's replacement __setattr__.
        let status = unsafe {
            pyo3::ffi::PyObject_GenericSetAttr(view.as_ptr(), name.as_ptr(), dictionary.as_ptr())
        };
        if status != 0 {
            return Err(PyErr::fetch(py));
        }
        Ok(view)
    })
}
