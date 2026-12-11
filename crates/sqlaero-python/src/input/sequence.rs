//! Canonical container facts and bounded forward acquisition at one boundary.

use super::ScalarTypes;
use crate::control::{Checkpoint, callback};
use crate::errors;
use pyo3::exceptions::{PyOverflowError, PyRuntimeError};
use pyo3::prelude::*;
use pyo3::types::{
    PyDict, PyFrozenSet, PyInt, PyIterator, PyList, PyModule, PySet, PyString, PyTuple,
};

use sqlaero_transcode::value::{ChunkRange, ChunkRef};

/// Canonical storage families, independent of the consumer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    List,
    Tuple,
    Dict,
    Set,
    FrozenSet,
    Range,
    Keys,
    Values,
    Items,
}

/// Recognize canonical container storage without invoking user protocols.
pub(crate) fn kind(value: &Bound<'_, PyAny>, types: &ScalarTypes) -> Option<Kind> {
    match container_kind(value) {
        Some(Kind::Tuple) if is_struct_time(value, types) => None,
        other => other,
    }
}

/// Recognize statically known rows without reading their values or calling Python code.
pub(crate) fn is_known_container(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    match container_kind(value) {
        None => Ok(false),
        Some(Kind::Tuple) if !value.is_exact_instance_of::<PyTuple>() => {
            let py = value.py();
            let modules = super::module_dict(py);
            let Some(module) = modules.get_item(PyString::from_bytes(py, b"sqlaero._sqlaero")?)?
            else {
                return Err(missing_scalar_registry(py));
            };
            let registry = module
                .cast::<PyModule>()?
                .dict()
                .get_item(PyString::from_bytes(py, b"_scalar_types")?)?
                .ok_or_else(|| missing_scalar_registry(py))?;
            let types = registry.extract::<PyRef<'_, ScalarTypes>>()?;
            Ok(!is_struct_time(value, &types))
        }
        Some(_) => Ok(true),
    }
}

fn missing_scalar_registry(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyRuntimeError>(py, "SQLAero scalar type registry is unavailable")
}

fn is_struct_time(value: &Bound<'_, PyAny>, types: &ScalarTypes) -> bool {
    value.get_type().is(types.struct_time.bind(value.py()))
}

fn container_kind(value: &Bound<'_, PyAny>) -> Option<Kind> {
    if value.is_instance_of::<PyList>() {
        return Some(Kind::List);
    }
    if value.is_instance_of::<PyTuple>() {
        return Some(Kind::Tuple);
    }
    if value.is_instance_of::<PyDict>() {
        return Some(Kind::Dict);
    }
    if value.is_instance_of::<PySet>() {
        return Some(Kind::Set);
    }
    if value.is_instance_of::<PyFrozenSet>() {
        return Some(Kind::FrozenSet);
    }
    if is_range(value) {
        return Some(Kind::Range);
    }
    // SAFETY: public canonical type identities only; no object layout is read.
    unsafe {
        let pointer = value.as_ptr();
        if pyo3::ffi::Py_IS_TYPE(pointer, &raw mut pyo3::ffi::PyDictKeys_Type) != 0 {
            Some(Kind::Keys)
        } else if pyo3::ffi::Py_IS_TYPE(pointer, &raw mut pyo3::ffi::PyDictValues_Type) != 0 {
            Some(Kind::Values)
        } else if pyo3::ffi::Py_IS_TYPE(pointer, &raw mut pyo3::ffi::PyDictItems_Type) != 0 {
            Some(Kind::Items)
        } else {
            None
        }
    }
}

#[inline]
fn is_range(value: &Bound<'_, PyAny>) -> bool {
    // SAFETY: the attached object is live; this only tests canonical identity.
    unsafe { pyo3::ffi::Py_IS_TYPE(value.as_ptr(), &raw mut pyo3::ffi::PyRange_Type) != 0 }
}

/// An immutable sequence whose integer values are already native.
#[derive(Clone, Copy)]
pub(crate) struct NativeIntegers {
    pub(crate) length: usize,
    range: ChunkRange,
}

/// A qualified native range or an iterator over its original Python values.
pub(crate) enum RangeSource<'py> {
    Native(NativeIntegers),
    Iterated(Forward<'py>),
}

impl<'py> RangeSource<'py> {
    #[inline]
    pub(crate) fn recognizes(source: &Bound<'_, PyAny>) -> bool {
        is_range(source)
    }

    /// Reuse one public length and the original boundary for both outcomes.
    /// Keep the value-only write and root projection callers specialized.
    #[inline(always)]
    pub(crate) fn prepare(
        source: &Bound<'py, PyAny>,
        active: &[usize],
        budget: Option<&dyn Checkpoint>,
        on_cycle: impl FnOnce(Python<'_>) -> PyErr,
    ) -> PyResult<Self> {
        check_cycle(source, active, budget, on_cycle)?;
        callback(source.py(), budget, || {
            let length = source.len()?;
            if let Some(integers) = NativeIntegers::from_range(source, length)? {
                return Ok(Self::Native(integers));
            }
            Ok(Self::Iterated(Forward::new(
                source,
                length,
                source.try_iter()?,
            )))
        })
    }
}

impl NativeIntegers {
    /// Qualify both endpoints so every selected term fits in signed storage.
    pub(crate) fn new(start: i64, step: i64, length: usize) -> Option<Self> {
        Some(Self {
            length,
            range: checked_range(start, step, length)?,
        })
    }

    fn from_range(source: &Bound<'_, PyAny>, length: usize) -> PyResult<Option<Self>> {
        if length < 32 && length != 1 {
            return Ok(None);
        }
        let start = source.getattr(c"start")?;
        // A range with one item reads only its starting value.
        let step = if length == 1 {
            None
        } else {
            Some(source.getattr(c"step")?)
        };
        if !start.is_exact_instance_of::<PyInt>()
            || step
                .as_ref()
                .is_some_and(|value| !value.is_exact_instance_of::<PyInt>())
        {
            return Ok(None);
        }
        let values = (|| {
            let start = start.extract::<i64>()?;
            let step = step.map_or(Ok(0), |value| value.extract::<i64>())?;
            Ok::<_, PyErr>((start, step))
        })();
        let (start, step) = match values {
            Ok(values) => values,
            Err(error) if error.is_instance_of::<PyOverflowError>(source.py()) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Self::new(start, step, length))
    }

    /// Qualification proves that terms at indices below length fit in i64.
    pub(crate) fn first_and_step(&self) -> (i64, i64) {
        let (start, step, _) = self.range.parts();
        (start, step)
    }

    pub(crate) fn get(&self, index: usize) -> Option<i64> {
        let (start, step, length) = self.range.parts();
        (index < length).then(|| start.wrapping_add(step.wrapping_mul(index as i64)))
    }

    /// Select a checked window within the progression. An empty window keeps
    /// the original start as there is no selected term.
    pub(crate) fn chunk_range(&self, start: usize, len: usize) -> Option<ChunkRange> {
        let (first, step, length) = self.range.parts();
        if start.checked_add(len)? > length {
            return None;
        }
        if start == 0 && len == length {
            return Some(self.range);
        }
        // For any selected term the endpoint check proves its exact value
        // fits, even when the product alone exceeds the signed range.
        let first = if len == 0 {
            first
        } else {
            first.wrapping_add(step.wrapping_mul(start as i64))
        };
        checked_range(first, step, len)
    }

    pub(crate) fn diagnostic_value(py: Python<'_>, value: i64) -> PyResult<Bound<'_, PyAny>> {
        crate::py_util::int_i64(py, value).map(Bound::into_any)
    }
}

fn checked_range(start: i64, step: i64, len: usize) -> Option<ChunkRange> {
    match ChunkRef::range(start, step, len)? {
        ChunkRef::Range(range) => Some(range),
        _ => None,
    }
}

/// Reject an active source before preparing a nested traversal.
pub(crate) fn check_cycle(
    value: &Bound<'_, PyAny>,
    active: &[usize],
    budget: Option<&dyn Checkpoint>,
    on_cycle: impl FnOnce(Python<'_>) -> PyErr,
) -> PyResult<()> {
    let py = value.py();
    if super::transparent::contains(py, active, value.as_ptr() as usize, budget)? {
        return Err(on_cycle(py));
    }
    Ok(())
}

/// Interpreter-owned descriptors for canonical set iteration.
pub(crate) struct Types {
    set_iter: Py<PyAny>,
    frozen_iter: Py<PyAny>,
}

impl Types {
    /// Resolve the built-in descriptors once for this interpreter.
    pub(super) fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            set_iter: py.get_type::<PySet>().getattr(c"__iter__")?.unbind(),
            frozen_iter: py.get_type::<PyFrozenSet>().getattr(c"__iter__")?.unbind(),
        })
    }

    /// Prepare a forward container. Dictionary storage uses its own access tools.
    pub(crate) fn prepare<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        kind: Kind,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Sequence<'py>> {
        let py = value.py();
        match kind {
            Kind::List => Ok(Sequence::List(value.cast::<PyList>()?.clone())),
            Kind::Tuple => Ok(Sequence::Tuple(value.cast::<PyTuple>()?.clone())),
            _ => callback(py, budget, || {
                let (length, iterator) = match kind {
                    Kind::Set => (
                        value.cast::<PySet>()?.len(),
                        self.set_iter
                            .bind(py)
                            .call1((value,))?
                            .cast_into::<PyIterator>()?,
                    ),
                    Kind::FrozenSet => (
                        value.cast::<PyFrozenSet>()?.len(),
                        self.frozen_iter
                            .bind(py)
                            .call1((value,))?
                            .cast_into::<PyIterator>()?,
                    ),
                    _ => (value.len()?, value.try_iter()?),
                };
                Ok(Sequence::Iterator(Forward::new(value, length, iterator)))
            }),
        }
    }
}

/// Recognize exact list or tuple storage without calling Python protocols.
#[inline(always)]
pub(crate) fn is_plain(value: &Bound<'_, PyAny>) -> bool {
    value.is_exact_instance_of::<PyList>() || value.is_exact_instance_of::<PyTuple>()
}

/// Retain a list item because its slot can change during consumption.
#[inline(always)]
pub(crate) fn list_item<'py>(
    list: &Bound<'py, PyList>,
    index: usize,
) -> PyResult<Bound<'py, PyAny>> {
    list.get_item(index)
}

/// Borrow immutable slots for as long as the tuple owner remains live.
#[inline(always)]
pub(crate) fn tuple_items<'a, 'py>(tuple: &'a Bound<'py, PyTuple>) -> &'a [Bound<'py, PyAny>] {
    tuple.as_slice()
}

/// A container with either direct slot access or one forward iterator.
pub(crate) enum Sequence<'py> {
    List(Bound<'py, PyList>),
    Tuple(Bound<'py, PyTuple>),
    Iterator(Forward<'py>),
}

impl<'py> Sequence<'py> {
    /// Recognize exact list and tuple storage without extended classification.
    #[inline(always)]
    pub(crate) fn plain(value: &Bound<'py, PyAny>) -> PyResult<Option<Self>> {
        if value.is_exact_instance_of::<PyList>() {
            Ok(Some(Self::List(value.cast::<PyList>()?.clone())))
        } else if value.is_exact_instance_of::<PyTuple>() {
            Ok(Some(Self::Tuple(value.cast::<PyTuple>()?.clone())))
        } else {
            Ok(None)
        }
    }

    /// Read the current extent, or the extent captured for a forward iterator.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::List(value) => value.len(),
            Self::Tuple(value) => value.len(),
            Self::Iterator(value) => value.length,
        }
    }

    /// Read the selected direct slot or advance the iterator once.
    pub(crate) fn item(
        &mut self,
        index: usize,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match self {
            Self::List(value) => list_item(value, index),
            Self::Tuple(value) => value.get_item(index),
            Self::Iterator(value) => value.next(budget).cloned(),
        }
    }

    /// Identify the live owner for cycle detection and budget checks.
    pub(crate) fn owner(&self) -> &Bound<'py, PyAny> {
        match self {
            Self::List(value) => value.as_any(),
            Self::Tuple(value) => value.as_any(),
            Self::Iterator(value) => &value.owner,
        }
    }
}

/// Visit consecutive exact compact integers and the first other live item.
#[inline(always)]
pub(crate) fn visit_compact_list_prefix<'py, FInt, FOther>(
    list: &Bound<'py, PyList>,
    length: usize,
    budget: Option<&dyn Checkpoint>,
    mut on_int: FInt,
    mut on_other: FOther,
) -> Result<usize, (usize, PyErr)>
where
    FInt: FnMut(i64) -> PyResult<()>,
    FOther: FnMut(Bound<'py, PyAny>),
{
    let py = list.py();
    for index in 0..length {
        let result = (|| {
            if index.is_multiple_of(256) {
                crate::control::checkpoint(py, budget)?;
            }
            #[cfg(not(Py_GIL_DISABLED))]
            // SAFETY: the attached GIL build protects the checked live list slot.
            // Only exact integer acquisition uses a borrowed slot, and the slot
            // is no longer used when the integer visitor runs.
            let item = unsafe {
                let ptr = pyo3::ffi::PyList_GetItem(list.as_ptr(), index as isize);
                if ptr.is_null() {
                    return Err(PyErr::fetch(py));
                }
                pyo3::Borrowed::from_ptr(py, ptr)
            };
            // The checked owning read retains the item across concurrent changes.
            #[cfg(Py_GIL_DISABLED)]
            let held = list.get_item(index)?;
            #[cfg(Py_GIL_DISABLED)]
            let item = held.as_borrowed();

            if item.is_exact_instance_of::<PyInt>() {
                // SAFETY: the exact type check above proves integer storage.
                let integer = unsafe { item.cast_unchecked::<PyInt>() };
                let mut overflow = 0;
                let value = super::integer::as_i64_with_overflow(&integer, &mut overflow);
                if overflow == 0 {
                    if value == -1
                        && let Some(error) = PyErr::take(py)
                    {
                        return Err(error);
                    }
                    on_int(value)?;
                    return Ok(true);
                }
            }
            #[cfg(not(Py_GIL_DISABLED))]
            let held = item.to_owned();
            on_other(held);
            Ok(false)
        })();
        match result {
            Ok(true) => (),
            Ok(false) => return Ok(index + 1),
            Err(error) => return Err((index, error)),
        }
    }
    Ok(length)
}

/// An exclusively owned Python iterator. The previous value stays alive until
/// the next value is acquired, because its finalizer can mutate the source.
pub(crate) struct Forward<'py> {
    pub(crate) owner: Bound<'py, PyAny>,
    pub(crate) length: usize,
    pub(crate) iterator: Bound<'py, PyIterator>,
    current: Option<Bound<'py, PyAny>>,
}

impl<'py> Forward<'py> {
    /// Keep the source alive across the lifetime of its canonical iterator.
    pub(super) fn new(
        owner: &Bound<'py, PyAny>,
        length: usize,
        iterator: Bound<'py, PyIterator>,
    ) -> Self {
        Self {
            owner: owner.clone(),
            length,
            iterator,
            current: None,
        }
    }

    /// Advance once, preserving the previous owner through acquisition.
    pub(crate) fn next(&mut self, budget: Option<&dyn Checkpoint>) -> PyResult<&Bound<'py, PyAny>> {
        self.next_mapped(budget, |item| Ok((item, None)))
    }

    /// Detect a size change after the final item, where no further next call
    /// would observe it. Native iteration still supplies its own earlier errors.
    pub(crate) fn check_length(&self) -> PyResult<()> {
        let value = &self.owner;
        let len = if let Ok(dict) = value.cast::<PyDict>() {
            dict.len()
        } else if let Ok(set) = value.cast::<PySet>() {
            set.len()
        } else if is_range(value) || value.is_instance_of::<PyFrozenSet>() {
            return Ok(());
        } else {
            value.len()?
        };
        if len == self.length {
            Ok(())
        } else {
            Err(changed_length(value.py()))
        }
    }

    /// Select part of an item, retaining its owner through the previous release.
    pub(super) fn next_mapped(
        &mut self,
        budget: Option<&dyn Checkpoint>,
        map: impl FnOnce(Bound<'py, PyAny>) -> PyResult<(Bound<'py, PyAny>, Option<Bound<'py, PyAny>>)>,
    ) -> PyResult<&Bound<'py, PyAny>> {
        let py = self.owner.py();
        callback(py, budget, || {
            let item = self
                .iterator
                .next()
                .transpose()?
                .ok_or_else(|| changed_length(py))?;
            let (next, owner) = map(item)?;
            drop(self.current.replace(next));
            drop(owner);
            self.current.as_ref().ok_or_else(|| changed_length(py))
        })
    }
}

/// Report a length change found outside the native iterator's own error path.
pub(crate) fn changed_length(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyRuntimeError>(
        py,
        "input container changed length during serialization",
    )
}

/// Retain tuple storage or take an owned snapshot of the current list slots.
pub(crate) fn snapshot_tuple_or_list<'py>(
    value: &Bound<'py, PyAny>,
    invalid: impl FnOnce() -> PyErr,
) -> PyResult<Bound<'py, PyTuple>> {
    if let Ok(tuple) = value.cast::<PyTuple>() {
        return Ok(tuple.clone());
    }
    let list = value.cast::<PyList>().map_err(|_| invalid())?;
    // SAFETY: The caller is attached and holds the list. CPython takes an
    // owned snapshot, synchronizing list access on free-threaded builds.
    let tuple = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(list.py(), pyo3::ffi::PyList_AsTuple(list.as_ptr()))?
    };
    Ok(tuple.cast_into::<PyTuple>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_integer_windows_check_subranges_and_exact_endpoints() {
        for (start, step, second, last) in [
            (i64::MIN, i64::MAX, -1, i64::MAX - 1),
            (i64::MAX, -i64::MAX, 0, -i64::MAX),
        ] {
            let integers = NativeIntegers::new(start, step, 3).unwrap();
            let window = integers.chunk_range(1, 2).unwrap();
            assert_eq!(window.parts(), (second, step, 2));
            assert_eq!(integers.get(2), Some(last));
            assert_eq!(integers.get(3), None);
            assert_eq!(integers.chunk_range(3, 0).unwrap().parts().2, 0);
            assert!(integers.chunk_range(2, 2).is_none());
            assert!(integers.chunk_range(1, usize::MAX).is_none());
            assert!(NativeIntegers::new(start, step, 4).is_none());
        }
    }
}
