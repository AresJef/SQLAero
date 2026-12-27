//! Optional named-record facts from actual tuple storage, without field getters.

use crate::control::{Checkpoint, callback};
use crate::errors;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyTuple, PyType};

/// The most recently validated immutable schema in this serialization.
pub(crate) struct RecordCache<'py> {
    py: Python<'py>,
    fields: Option<Py<PyTuple>>,
}

impl<'py> RecordCache<'py> {
    /// Start a cache tied to this attached serialization.
    pub(crate) fn new(py: Python<'py>) -> Self {
        Self { py, fields: None }
    }
}

/// Names retained only for the current record unless the cache proves them safe.
pub(crate) struct Names<'py> {
    fields: Bound<'py, PyTuple>,
}

impl<'py> Names<'py> {
    /// Read the original name at its positional slot.
    pub(crate) fn get(&self, index: usize) -> PyResult<Bound<'py, PyAny>> {
        self.fields.get_item(index)
    }
}

/// Resolve the live schema and validate the width of this particular record.
pub(crate) fn names<'py>(
    value: &Bound<'py, PyAny>,
    budget: Option<&dyn Checkpoint>,
    cache: &mut RecordCache<'_>,
) -> PyResult<Option<Names<'py>>> {
    if value.is_exact_instance_of::<PyTuple>() {
        return Ok(None);
    }
    let tuple = value.cast::<PyTuple>()?;
    let py = value.py();
    callback(py, budget, || {
        let typ = value.get_type();
        let exact_type = typ.is_exact_instance_of::<PyType>();
        // An ordinary namedtuple declares its schema directly. Recheck the
        // namespace at each visit: callbacks may replace _fields or remove a
        // family marker. The cache never keeps the class or its namespace alive.
        let fields = if exact_type {
            crate::control::checkpoint(py, budget)?;
            declared_fields(&typ)?
        } else {
            None
        };
        let fields = if let Some(fields) = fields {
            fields
        } else {
            // PyO3 owns the pinned ABI's type layout. The critical section
            // covers only the immediate MRO reference acquisition.
            let mro =
                pyo3::sync::critical_section::with_critical_section(typ.as_any(), || typ.mro());
            let mut fields = None;
            // An exact type's own namespace has already been inspected.
            for (index, base) in mro.iter().enumerate().skip(usize::from(exact_type)) {
                if index.is_multiple_of(256) {
                    crate::control::checkpoint(py, budget)?;
                }
                fields = declared_fields(&base.cast_into::<PyType>()?)?;
                if fields.is_some() {
                    break;
                }
            }
            let Some(fields) = fields else {
                return Ok(None);
            };
            fields
        };
        let fields = fields.cast_into::<PyTuple>().map_err(|_| {
            errors::builtin_message::<PyTypeError>(
                py,
                "namedtuple field metadata must have actual tuple storage",
            )
        })?;
        if fields.len() != tuple.len() {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "namedtuple field metadata does not match its actual tuple width",
            ));
        }
        let eligible = exact_type && fields.is_exact_instance_of::<PyTuple>();
        if eligible
            && cache
                .fields
                .as_ref()
                .is_some_and(|cached| cached.bind(cache.py).is(&fields))
        {
            for _ in (0..fields.len()).step_by(256) {
                crate::control::checkpoint(py, budget)?;
            }
        } else {
            let mut cacheable = eligible;
            for field in 0..fields.len() {
                if field.is_multiple_of(256) {
                    crate::control::checkpoint(py, budget)?;
                }
                let name = fields.get_borrowed_item(field)?;
                if !name.is_instance_of::<PyString>() {
                    return Err(errors::builtin_message::<PyTypeError>(
                        py,
                        "namedtuple field names must have actual str storage",
                    ));
                }
                cacheable &= name.is_exact_instance_of::<PyString>();
            }
            // Only an exact tuple of exact strings survives the current
            // record. Replacing the entry cannot run a Python finalizer.
            if cacheable {
                cache.fields = Some(fields.clone().unbind());
            }
        }
        Ok(Some(Names { fields }))
    })
}

fn declared_fields<'py>(typ: &Bound<'py, PyType>) -> PyResult<Option<Bound<'py, PyAny>>> {
    let py = typ.py();
    // SAFETY: typ is live and protected while PyType_GetDict acquires a new
    // strong reference. A non-null result transfers that reference to Bound.
    let namespace = pyo3::sync::critical_section::with_critical_section(typ.as_any(), || unsafe {
        let raw = pyo3::ffi::PyType_GetDict(typ.as_type_ptr());
        (!raw.is_null()).then(|| Bound::<PyAny>::from_owned_ptr(py, raw))
    })
    .ok_or_else(|| {
        PyErr::take(py).unwrap_or_else(|| {
            errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(
                py,
                "a live tuple base has no class namespace",
            )
        })
    })?
    .cast_into::<PyDict>()?;
    let Some(fields) = namespace.get_item("_fields")? else {
        return Ok(None);
    };
    // A subclass only supplies a schema when its own namespace qualifies.
    if namespace.contains("_make")?
        && namespace.contains("_asdict")?
        && namespace.contains("_replace")?
    {
        Ok(Some(fields))
    } else {
        Ok(None)
    }
}
