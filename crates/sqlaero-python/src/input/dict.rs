//! Canonical dictionary and view access without target policy.

use super::sequence::{Forward, Kind};
use crate::control::{Checkpoint, callback};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyStringData, PyStringMethods, PyTuple};
use smallvec::SmallVec;
use std::ptr;

/// Entry borrowed from the cursor's owned references for one synchronous visit.
pub(crate) struct DictEntry<'a, 'py> {
    pub key: &'a Bound<'py, PyAny>,
    pub value: &'a Bound<'py, PyAny>,
    pub exact_str_key: Option<&'a Bound<'py, PyString>>,
    pub position: isize,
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
    begin: impl FnOnce(usize) -> T,
    mut visit: impl FnMut(&mut T, usize, PyResult<DictEntry<'_, 'py>>) -> PyResult<()>,
) -> PyResult<Direct<'py>> {
    let mut direct = Direct::prepare(source, budget)?;
    let length = direct.length;
    let mut state = begin(length);
    let py = source.py();
    for index in 0..length {
        let checkpoint = if index.is_multiple_of(256) {
            crate::control::checkpoint(py, budget)
        } else {
            Ok(())
        };
        let entry = checkpoint
            .and_then(|()| direct.next(budget))
            .and_then(|()| {
                let (key, value) = direct
                    .current
                    .as_ref()
                    .ok_or_else(|| super::sequence::changed_length(py))?;
                Ok(DictEntry {
                    exact_str_key: key.cast_exact::<PyString>().ok(),
                    position: direct.position,
                    key,
                    value,
                })
            });
        visit(&mut state, index, entry)?;
    }
    if length != 0
        && let Err(error) = direct.check_length()
    {
        visit(&mut state, length, Err(error))?;
    }
    Ok(direct)
}

/// Collect an identity-checked prefix of exact strings before visiting values.
pub(crate) fn exact_str_prefix<'py>(
    source: &Bound<'py, PyAny>,
    length: usize,
    limit: usize,
    first_position: isize,
    first_key: &Bound<'py, PyAny>,
) -> PyResult<Option<SmallVec<[Bound<'py, PyAny>; 4]>>> {
    if length <= 1 || length > limit || first_position as usize > limit {
        return Ok(None);
    }
    let Ok(dict) = source.cast_exact::<PyDict>() else {
        return Ok(None);
    };
    let py = source.py();
    let max_position = limit.saturating_mul(4);
    let mut prefix = SmallVec::<[Bound<'py, PyAny>; 4]>::new();
    let within_span = pyo3::sync::critical_section::with_critical_section(dict, || {
        if dict.len() != length {
            return Ok(false);
        }
        let mut position = 0;
        let mut key = ptr::null_mut();
        for _ in 0..length {
            // SAFETY: the live dictionary is protected by its critical section.
            // Exact strings are immutable. No callback or exception construction
            // occurs in this loop, and retained keys become owned under the lock.
            let key = unsafe {
                if ffi::PyDict_Next(dict.as_ptr(), &mut position, &mut key, ptr::null_mut()) == 0 {
                    break;
                }
                pyo3::Borrowed::from_ptr(py, key)
            };
            if position as usize > max_position {
                return Ok(false);
            }
            if !key.is_exact_instance_of::<PyString>() {
                break;
            }
            prefix.try_reserve(1).map_err(|_| ())?;
            prefix.push(key.to_owned());
        }
        Ok(true)
    })
    .map_err(|()| crate::errors::memory_error(py))?;
    Ok((within_span && prefix.first().is_some_and(|key| key.is(first_key))).then_some(prefix))
}

/// Borrow a small ASCII key from its immutable, cursor-owned string storage.
#[inline]
pub(crate) fn short_ascii_key<'a>(key: &'a Bound<'_, PyString>) -> PyResult<Option<&'a str>> {
    // SAFETY: the bound string retains the immutable canonical data throughout
    // the returned borrow, including across later changes to the dictionary.
    let PyStringData::Ucs1(bytes) = (unsafe { key.data()? }) else {
        return Ok(None);
    };
    // Below 64 code points the common Unicode reader has no byte checkpoint.
    if bytes.len() >= 64 || !bytes.is_ascii() {
        return Ok(None);
    }
    // SAFETY: all examined bytes are ASCII and therefore complete UTF-8.
    Ok(Some(unsafe { std::str::from_utf8_unchecked(bytes) }))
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
