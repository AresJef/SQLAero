//! Root argument protocol checks, split at the first possible ABC callback.

use super::{ScalarTypes, module_dict, provider_key};
use crate::control::{Checkpoint, callback};
use crate::errors;
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::sync::critical_section::with_critical_section;
use pyo3::types::{PyDict, PyInt, PyList, PyModule, PyString, PyTuple, PyType};
use std::sync::OnceLock;

pub(super) struct Cache {
    module: Py<PyString>,
    name: Py<PyString>,
    first: OnceLock<(Py<PyModule>, Py<PyType>)>,
}

impl Cache {
    pub(super) fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            module: provider_key(py, b"collections.abc")?,
            name: provider_key(py, b"AsyncIterable")?,
            first: OnceLock::new(),
        })
    }

    pub(super) fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.module)?;
        visit.call(&self.name)?;
        if let Some((module, abc)) = self.first.get() {
            visit.call(module)?;
            visit.call(abc)?;
        }
        Ok(())
    }

    fn loaded<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyType>>> {
        let Some(module) = module_dict(py).get_item(self.module.bind(py))? else {
            return Ok(None);
        };
        let Ok(module) = module.cast::<PyModule>() else {
            return Ok(None);
        };
        let Some(value) = module.dict().get_item(self.name.bind(py))? else {
            return Ok(None);
        };
        if let Some((owner, abc)) = self.first.get()
            && owner.is(module)
            && abc.is(&value)
        {
            return Ok(Some(abc.bind(py).clone()));
        }
        let abc = value.cast_into::<PyType>()?;
        // A replacement module or export belongs to this operation alone. Publication
        // finishes before any subclass hook runs, including on reentry.
        if self.first.get().is_none() {
            let _ = self
                .first
                .set((module.clone().unbind(), abc.clone().unbind()));
        }
        Ok(Some(abc))
    }
}

fn reject(py: Python<'_>) -> PyErr {
    errors::builtin_message::<pyo3::exceptions::PyTypeError>(
        py,
        "args must be synchronous, not AsyncIterable",
    )
}

/// Return the class's own declaration, distinguishing absence from None.
fn declared_aiter(typ: &Bound<'_, PyType>) -> PyResult<Option<bool>> {
    let py = typ.py();
    let namespace = with_critical_section(typ.as_any(), || {
        // SAFETY: the live type is protected while CPython takes a strong
        // reference to its own dictionary. Transfer that reference to Bound.
        unsafe { Bound::<PyAny>::from_owned_ptr_or_err(py, ffi::PyType_GetDict(typ.as_type_ptr())) }
    })?
    .cast_into::<PyDict>()?;
    // Even a dictionary lookup can invoke equality on a colliding user key.
    // Compare Unicode storage directly and never bind the value as a descriptor.
    let declaration = std::cell::Cell::new(None);
    namespace.locked_for_each(|key, value| {
        if let Ok(name) = key.cast::<PyString>()
            && name.as_borrowed() == "__aiter__"
        {
            declaration.set(Some(!value.is_none()));
        }
        Ok(())
    })?;
    Ok(declaration.get())
}

/// Check actual protocol definitions without binding descriptors or metaclass hooks.
pub(crate) fn root_structure(value: &Bound<'_, PyAny>) -> PyResult<()> {
    // These immutable built-in types have no async definition. They
    // still participate in virtual registration checks like every other root.
    if value.is_exact_instance_of::<PyList>()
        || value.is_exact_instance_of::<PyTuple>()
        || value.is_exact_instance_of::<PyDict>()
        || value.is_exact_instance_of::<PyInt>()
        || value.is_exact_instance_of::<PyString>()
    {
        return Ok(());
    }
    let typ = value.get_type();
    let mro = with_critical_section(typ.as_any(), || typ.mro());
    let py = value.py();
    let object = py.get_type::<PyAny>();
    let list = py.get_type::<PyList>();
    let tuple = py.get_type::<PyTuple>();
    let dict = py.get_type::<PyDict>();
    for base in mro.iter() {
        // Later mixins can still declare async iteration after a built-in base.
        if base.is(&object) || base.is(&list) || base.is(&tuple) || base.is(&dict) {
            continue;
        }
        match declared_aiter(base.cast::<PyType>()?)? {
            Some(false) => return Ok(()),
            Some(true) => return Err(reject(value.py())),
            None => (),
        }
    }
    // A native type may supply only a slot. CPython can also retain a generic
    // slot for an explicit None, so consult it only after the MRO scan.
    let has_slot = with_critical_section(typ.as_any(), || {
        // SAFETY: the retained actual type is ready. PyType_GetSlot handles a
        // missing async table and returns a nullable slot which we never invoke.
        unsafe { !ffi::PyType_GetSlot(typ.as_type_ptr(), ffi::Py_am_aiter).is_null() }
    });
    if has_slot {
        return Err(reject(value.py()));
    }
    Ok(())
}

/// Run after structural validation and owner checks, with no locks held.
pub(crate) fn root_virtual(
    value: &Bound<'_, PyAny>,
    types: &ScalarTypes,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    let py = value.py();
    if let Some(abc) = types.async_iterable.loaded(py)?
        && callback(py, Some(budget), || value.get_type().is_subclass(&abc))?
    {
        return Err(reject(py));
    }
    Ok(())
}
