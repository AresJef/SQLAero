//! Canonical dictionary and view access without target policy.

use super::sequence::{Forward, Kind};
use crate::control::{Checkpoint, callback};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyTuple};
use std::ptr;

/// Storage facts observed before any entry is read.
pub(crate) struct DictFacts {
    pub len: usize,
    pub exact_dict: bool,
}

/// Owned references from one canonical dictionary entry.
pub(crate) struct DictEntry<'py> {
    pub key: Bound<'py, PyAny>,
    pub value: Bound<'py, PyAny>,
    pub exact_str_key: bool,
}

/// Interpreter-owned descriptors bypass dictionary subclass overrides.
pub(crate) struct DictTypes {
    values: Py<PyAny>,
}

impl DictTypes {
    /// Resolve unbound dictionary descriptors for this interpreter.
    pub(super) fn new(py: Python<'_>) -> PyResult<Self> {
        let dict = py.get_type::<PyDict>();
        Ok(Self {
            values: dict.getattr(c"values")?.unbind(),
        })
    }

    /// Prepare positional dictionary storage without creating item tuples.
    pub(crate) fn values<'py>(
        &self,
        source: &Bound<'py, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Forward<'py>> {
        let py = source.py();
        callback(py, budget, || {
            let length = source.cast::<PyDict>()?.len();
            let view = self.values.bind(py).call1((source,))?;
            Ok(Forward::new(source, length, view.try_iter()?))
        })
    }
}

unsafe extern "C" {
    fn sqlaero_dict_next(
        dict: *mut ffi::PyObject,
        length: isize,
        position: *mut isize,
        key: *mut *mut ffi::PyObject,
        value: *mut *mut ffi::PyObject,
    ) -> std::ffi::c_int;
}

/// Live canonical storage cursor retaining the current entry and the reusable
/// item slot when it holds a different entry.
pub(crate) struct Direct<'py> {
    source: Bound<'py, PyDict>,
    pub(crate) length: usize,
    position: isize,
    previous: Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>,
    current: Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>,
}

impl<'py> Direct<'py> {
    pub(crate) fn prepare(
        source: &Bound<'py, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Self> {
        callback(source.py(), budget, || {
            let source = source.cast::<PyDict>()?.clone();
            Ok(Self {
                length: source.len(),
                source,
                position: 0,
                previous: None,
                current: None,
            })
        })
    }

    #[inline]
    fn next(&mut self, budget: Option<&dyn Checkpoint>) -> PyResult<()> {
        let py = self.source.py();
        callback(py, budget, || {
            let mut key = ptr::null_mut();
            let mut value = ptr::null_mut();
            // SAFETY: the actual dict stays owned. The shim verifies the size
            // and returns new references before leaving its critical section.
            let status = unsafe {
                sqlaero_dict_next(
                    self.source.as_ptr(),
                    self.length as isize,
                    &mut self.position,
                    &mut key,
                    &mut value,
                )
            };
            if status < 0 {
                return Err(crate::errors::builtin_message::<
                    pyo3::exceptions::PyRuntimeError,
                >(
                    py, "dictionary changed size during iteration"
                ));
            }
            if status == 0 {
                return Err(super::sequence::changed_length(py));
            }
            // SAFETY: success transfers both new references after the shim
            // releases the dictionary lock.
            let entry = unsafe {
                (
                    Bound::from_owned_ptr(py, key),
                    Bound::from_owned_ptr(py, value),
                )
            };
            let dropped = std::mem::replace(&mut self.previous, self.current.replace(entry));
            if dropped.is_some() {
                // Reusing the cached item retires its old contents before
                // releasing the intervening item. Both releases occur after
                // acquisition and before the callback's tail checkpoint.
                drop(dropped);
                drop(self.previous.take());
            }
            Ok(())
        })
    }

    fn check_length(&self) -> PyResult<()> {
        if self.source.len() != self.length {
            return Err(super::sequence::changed_length(self.source.py()));
        }
        Ok(())
    }
}

/// Visit entries in insertion order, with no view or item tuple.
pub(crate) fn visit_entries<'py, T>(
    source: &Bound<'py, PyAny>,
    budget: Option<&dyn Checkpoint>,
    begin: impl FnOnce(DictFacts) -> T,
    mut visit: impl FnMut(&mut T, usize, PyResult<DictEntry<'py>>) -> PyResult<()>,
) -> PyResult<Direct<'py>> {
    let mut direct = Direct::prepare(source, budget)?;
    let length = direct.length;
    let mut state = begin(DictFacts {
        len: length,
        exact_dict: source.is_exact_instance_of::<PyDict>(),
    });
    let py = source.py();
    for index in 0..length {
        let entry = (|| {
            if index.is_multiple_of(256) {
                crate::control::checkpoint(py, budget)?;
            }
            direct.next(budget)?;
            let (key, value) = direct
                .current
                .as_ref()
                .ok_or_else(|| super::sequence::changed_length(py))?;
            Ok(DictEntry {
                exact_str_key: key.is_exact_instance_of::<PyString>(),
                key: key.clone(),
                value: value.clone(),
            })
        })();
        visit(&mut state, index, entry)?;
    }
    if length != 0
        && let Err(error) = direct.check_length()
    {
        visit(&mut state, length, Err(error))?;
    }
    Ok(direct)
}

/// Visit only positional values of a prepared dictionary or canonical view.
pub(crate) fn visit_values<'py>(
    forward: &mut Forward<'py>,
    kind: Kind,
    budget: Option<&dyn Checkpoint>,
    mut visit: impl FnMut(usize, PyResult<&Bound<'py, PyAny>>) -> PyResult<()>,
) -> PyResult<()> {
    for index in 0..forward.length {
        let item = if kind == Kind::Items {
            forward.next_mapped(budget, |pair| {
                let value = item_value(&pair)?;
                Ok((value, Some(pair)))
            })
        } else {
            forward.next(budget)
        };
        visit(index, item)?;
    }
    if let Err(error) = forward.check_length() {
        visit(forward.length, Err(error))?;
    }
    Ok(())
}

/// Read the value directly from a canonical items-view tuple.
pub(crate) fn item_value<'py>(item: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    item.cast::<PyTuple>()?.get_item(1)
}
