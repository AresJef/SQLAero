//! Root argument protocol checks, split at the first possible ABC callback.

use super::{ScalarTypes, module_dict, provider_key};
use crate::control::{Checkpoint, callback};
use crate::errors;
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::types::{PyModule, PyString, PyType};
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
        if let Some((owner, abc)) = self.first.get()
            && owner.is(&module)
        {
            return Ok(Some(abc.bind(py).clone()));
        }
        let Ok(module) = module.cast::<PyModule>() else {
            return Ok(None);
        };
        let Some(abc) = module.dict().get_item(self.name.bind(py))? else {
            return Ok(None);
        };
        let abc = abc.cast_into::<PyType>()?;
        // A replacement module belongs to this operation alone. Publication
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

fn has_aiter(typ: &Bound<'_, PyType>) -> bool {
    pyo3::sync::critical_section::with_critical_section(typ.as_any(), || {
        // SAFETY: the retained actual type is ready. PyType_GetSlot handles a
        // missing async table and returns a nullable slot which we never invoke.
        unsafe { !pyo3::ffi::PyType_GetSlot(typ.as_type_ptr(), pyo3::ffi::Py_am_aiter).is_null() }
    })
}

/// Check actual protocol slots without binding descriptors or metaclass hooks.
pub(crate) fn root_structure(value: &Bound<'_, PyAny>) -> PyResult<()> {
    let typ = value.get_type();
    if has_aiter(&typ) {
        return Err(reject(value.py()));
    }
    // A native subtype can have an empty async table of its own. Retain
    // the actual hierarchy before examining inherited slots independently.
    let mro = pyo3::sync::critical_section::with_critical_section(typ.as_any(), || typ.mro());
    for base in mro.iter().skip(1) {
        if has_aiter(base.cast::<PyType>()?) {
            return Err(reject(value.py()));
        }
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
