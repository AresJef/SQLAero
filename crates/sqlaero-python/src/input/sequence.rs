//! Canonical container facts and bounded forward acquisition at one boundary.

use super::ScalarTypes;
#[cfg(all(Py_3_15, Py_GIL_DISABLED))]
use super::control::Control;
use super::control::{Checkpoint, callback};
use crate::errors;
use pyo3::exceptions::{PyIndexError, PyOverflowError, PyRuntimeError};
use pyo3::prelude::*;
use pyo3::types::{
    PyDict, PyFrozenSet, PyInt, PyIterator, PyList, PyModule, PySet, PyString, PyTuple,
};
use std::cell::RefCell;

/// Recognition is shared; a target selects the source projection it needs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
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

pub(super) fn kind(value: &Bound<'_, PyAny>, types: &ScalarTypes) -> Option<Kind> {
    match container_kind(value) {
        Some(Kind::Tuple) if is_struct_time(value, types) => None,
        other => other,
    }
}

/// Recognize statically known rows without reading their values or calling Python code.
pub(super) fn is_known_row(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    match container_kind(value) {
        None => Ok(false),
        Some(Kind::Tuple) if !value.is_exact_instance_of::<PyTuple>() => {
            let py = value.py();
            // SAFETY: the borrowed module dictionary belongs to this attached
            // interpreter. Take owned references without invoking import hooks.
            let modules =
                unsafe { Bound::from_borrowed_ptr(py, pyo3::ffi::PyImport_GetModuleDict()) }
                    .cast_into::<PyDict>()?;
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
    start: i64,
    step: i64,
}

pub(crate) enum RangeSource<'py> {
    Native(NativeIntegers),
    Iterated(Sequence<'py>),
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
    ) -> PyResult<Self> {
        check_cycle(source, active, budget)?;
        callback(source.py(), budget, || {
            let length = source.len()?;
            if let Some(integers) = NativeIntegers::from_range(source, length)? {
                return Ok(Self::Native(integers));
            }
            Sequence::forward(source, length, source.try_iter()?, IteratorMode::General)
                .map(Self::Iterated)
        })
    }
}

impl NativeIntegers {
    /// Qualify both endpoints so every selected term fits in signed storage.
    pub(crate) fn new(start: i64, step: i64, length: usize) -> Option<Self> {
        let offset = length.saturating_sub(1) as i128;
        let end = offset
            .checked_mul(i128::from(step))?
            .checked_add(i128::from(start))?;
        i64::try_from(end).ok()?;
        Some(Self {
            length,
            start,
            step,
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
        (self.start, self.step)
    }

    pub(crate) fn get(&self, index: usize) -> Option<i64> {
        // Both endpoints fit i64, so modular arithmetic gives the exact
        // value even when the product alone exceeds the signed range.
        (index < self.length).then(|| {
            self.start
                .wrapping_add(self.step.wrapping_mul(index as i64))
        })
    }

    pub(crate) fn diagnostic_value(py: Python<'_>, value: i64) -> PyResult<Bound<'_, PyAny>> {
        // SAFETY: the attached public constructor returns a new exact int or
        // NULL with its original exception. Only used for failure diagnostics.
        unsafe { Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyLong_FromLongLong(value)) }
    }
}

fn check_cycle(
    value: &Bound<'_, PyAny>,
    active: &[usize],
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    if super::transparent::contains(value.py(), active, value.as_ptr() as usize, budget)? {
        return Err(errors::client(
            value.py(),
            sqlaero_core::error::ClientErrorCode::ContainerNesting,
            "input contains a true cycle; current request was not sent",
        ));
    }
    Ok(())
}

/// Do not acquire keys for a positional consumer which needs only values.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Projection {
    Values,
    Entries,
}

pub(crate) struct Types {
    dict_values: Py<PyAny>,
    dict_items: Py<PyAny>,
    set_iter: Py<PyAny>,
    frozen_iter: Py<PyAny>,
}

impl Types {
    pub(super) fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            dict_values: py.get_type::<PyDict>().getattr(c"values")?.unbind(),
            dict_items: py.get_type::<PyDict>().getattr(c"items")?.unbind(),
            set_iter: py.get_type::<PySet>().getattr(c"__iter__")?.unbind(),
            frozen_iter: py.get_type::<PyFrozenSet>().getattr(c"__iter__")?.unbind(),
        })
    }

    pub(super) fn prepare<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        kind: Kind,
        projection: Projection,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Sequence<'py>> {
        let py = value.py();
        if kind == Kind::List {
            return Ok(Sequence::List(value.cast::<PyList>()?.clone()));
        }
        if kind == Kind::Tuple {
            return Ok(Sequence::Tuple(value.cast::<PyTuple>()?.clone()));
        }
        callback(py, budget, || {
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
                _ => {
                    let projected = match kind {
                        Kind::Dict => {
                            let descriptor = if projection == Projection::Entries {
                                &self.dict_items
                            } else {
                                &self.dict_values
                            };
                            descriptor.bind(py).call1((value,))?
                        }
                        _ => value.clone(),
                    };
                    (projected.len()?, projected.try_iter()?)
                }
            };
            let mode = match (kind, projection) {
                (Kind::Items, Projection::Values) => IteratorMode::ItemValue,
                (
                    Kind::Dict | Kind::Keys | Kind::Values | Kind::Set | Kind::FrozenSet,
                    Projection::Values,
                ) => IteratorMode::OwnedValue,
                _ => IteratorMode::General,
            };
            Sequence::forward(value, length, iterator, mode)
        })
    }
}

pub(crate) enum Sequence<'py> {
    List(Bound<'py, PyList>),
    Tuple(Bound<'py, PyTuple>),
    Iterator(Box<IterSequence<'py>>),
}

enum Acquire<'py> {
    Current(Option<Bound<'py, PyAny>>),
    Next(Option<Bound<'py, PyIterator>>),
    Outside,
}

enum IteratorMode {
    General,
    OwnedValue,
    ItemValue,
}

struct IterState<'py> {
    // Taken out before advancing: no RefCell guard survives a Python API call.
    iterator: Option<Bound<'py, PyIterator>>,
    consumed: usize,
    current: Option<Bound<'py, PyAny>>,
}

pub(crate) struct IterSequence<'py> {
    owner: Bound<'py, PyAny>,
    length: usize,
    mode: IteratorMode,
    state: RefCell<IterState<'py>>,
}

impl<'py> IterSequence<'py> {
    pub(crate) fn supports_owned_iteration(&self) -> bool {
        matches!(
            self.mode,
            IteratorMode::OwnedValue | IteratorMode::ItemValue
        )
    }

    pub(crate) fn len(&self) -> usize {
        self.length
    }

    pub(crate) fn identity(&self) -> usize {
        self.owner.as_ptr() as usize
    }

    /// Read one value from an exclusively owned forward traversal.
    /// Batch sources keep the general path for a retained rollover value.
    pub(crate) fn next_owned_value(
        &mut self,
        budget: &dyn Checkpoint,
        #[cfg(all(Py_3_15, Py_GIL_DISABLED))] control: Option<&Control<'_>>,
    ) -> PyResult<&Bound<'py, PyAny>> {
        let py = self.owner.py();
        let state = self.state.get_mut();
        let acquire = || {
            let iterator = state.iterator.as_mut().ok_or_else(|| {
                errors::builtin_message::<PyRuntimeError>(
                    py,
                    "container acquisition was re-entered",
                )
            })?;
            let observed = iterator.next().transpose()?.ok_or_else(|| {
                errors::builtin_message::<PyRuntimeError>(
                    py,
                    "input container changed length during escape",
                )
            })?;
            let next = if matches!(self.mode, IteratorMode::ItemValue) {
                observed.cast::<PyTuple>()?.get_item(1)?
            } else {
                observed
            };
            state.consumed += 1;
            // The old value can run a finalizer. Retain the newly acquired
            // value and its source until after this state transition.
            drop(state.current.replace(next));
            Ok(())
        };
        #[cfg(all(Py_3_15, Py_GIL_DISABLED))]
        if let Some(control) = control {
            control.callback(py, acquire)?;
        } else {
            callback(py, Some(budget), acquire)?;
        }
        #[cfg(not(all(Py_3_15, Py_GIL_DISABLED)))]
        callback(py, Some(budget), acquire)?;
        state.current.as_ref().ok_or_else(|| {
            errors::builtin_message::<PyIndexError>(py, "current container item is unavailable")
        })
    }
}

impl<'py> Sequence<'py> {
    #[inline]
    fn forward(
        owner: &Bound<'py, PyAny>,
        length: usize,
        iterator: Bound<'py, PyIterator>,
        mode: IteratorMode,
    ) -> PyResult<Self> {
        Ok(Self::Iterator(super::boxed(
            owner.py(),
            IterSequence {
                owner: owner.clone(),
                length,
                mode,
                state: RefCell::new(IterState {
                    iterator: Some(iterator),
                    consumed: 0,
                    current: None,
                }),
            },
        )?))
    }

    pub(crate) fn plain(value: &Bound<'py, PyAny>) -> PyResult<Option<Self>> {
        if value.is_exact_instance_of::<PyList>() {
            Ok(Some(Self::List(value.cast::<PyList>()?.clone())))
        } else if value.is_exact_instance_of::<PyTuple>() {
            Ok(Some(Self::Tuple(value.cast::<PyTuple>()?.clone())))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn from(
        value: &Bound<'py, PyAny>,
        types: &ScalarTypes,
        active: &[usize],
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<Self>> {
        if let Some(value) = Self::plain(value)? {
            return Ok(Some(value));
        }
        let Some(kind) = kind(value, types) else {
            return Ok(None);
        };
        check_cycle(value, active, budget)?;
        types
            .sequences
            .prepare(value, kind, Projection::Values, budget)
            .map(Some)
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::List(value) => value.len(),
            Self::Tuple(value) => value.len(),
            Self::Iterator(value) => value.length,
        }
    }

    #[inline]
    pub(crate) fn row_item(
        &self,
        index: usize,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.map_row_item(index, budget, |value| value, |_| None)
    }

    #[cfg(Py_GIL_DISABLED)]
    #[inline]
    pub(crate) fn row_item_borrowing_tuple<'row>(
        &'row self,
        index: usize,
        budget: Option<&dyn Checkpoint>,
        allow_tuple_borrow: bool,
        owned: &'row mut Option<Bound<'py, PyAny>>,
    ) -> PyResult<&'row Bound<'py, PyAny>> {
        self.map_row_item(
            index,
            budget,
            move |value| &*owned.insert(value),
            // The retained tuple owns these immutable slots throughout binding.
            |tuple| {
                if allow_tuple_borrow {
                    tuple.as_slice().get(index)
                } else {
                    None
                }
            },
        )
    }

    #[inline]
    fn map_row_item<'row, T>(
        &'row self,
        index: usize,
        budget: Option<&dyn Checkpoint>,
        own: impl FnOnce(Bound<'py, PyAny>) -> T,
        borrow_tuple: impl FnOnce(&'row Bound<'py, PyTuple>) -> Option<T>,
    ) -> PyResult<T> {
        let item = match self {
            Self::List(value) => value.get_item(index)?,
            Self::Tuple(value) => {
                if let Some(item) = borrow_tuple(value) {
                    return Ok(item);
                }
                value.get_item(index)?
            }
            Self::Iterator(_) => self.get(index, budget)?,
        };
        Ok(own(item))
    }

    pub(crate) fn get(
        &self,
        index: usize,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Self::Iterator(value) = self else {
            return self.row_item(index, budget);
        };
        let py = value.owner.py();
        callback(py, budget, || {
            let prepared = {
                let mut state = value.state.try_borrow_mut().map_err(|_| {
                    errors::builtin_message::<PyRuntimeError>(
                        py,
                        "container acquisition was re-entered",
                    )
                })?;
                if state.consumed != 0 && index == state.consumed - 1 {
                    Acquire::Current(state.current.clone())
                } else if index != state.consumed || index >= value.length {
                    Acquire::Outside
                } else {
                    Acquire::Next(state.iterator.take())
                }
            };
            // Exception construction also happens after the state borrow ends.
            let mut iterator = match prepared {
                Acquire::Current(value) => {
                    return value.ok_or_else(|| {
                        errors::builtin_message::<PyIndexError>(
                            py,
                            "current container item is unavailable",
                        )
                    });
                }
                Acquire::Outside => {
                    return Err(errors::builtin_message::<PyIndexError>(
                        py,
                        "container access is outside its forward or retained rollover row",
                    ));
                }
                Acquire::Next(iterator) => iterator.ok_or_else(|| {
                    errors::builtin_message::<PyRuntimeError>(
                        py,
                        "container acquisition was re-entered",
                    )
                })?,
            };
            let acquired = iterator.next().transpose();
            // Restore the iterator before propagating an error or dropping an
            // old Python owner. No state guard spans either operation.
            {
                let mut state = value.state.try_borrow_mut().map_err(|_| {
                    errors::builtin_message::<PyRuntimeError>(
                        py,
                        "container state could not be restored",
                    )
                })?;
                state.iterator = Some(iterator);
            }
            let next = acquired?.ok_or_else(|| {
                errors::builtin_message::<PyRuntimeError>(
                    py,
                    "input container changed length during escape",
                )
            })?;
            // A dict_items mapping proxy may forward values() to an overridden
            // dict-subclass method. Read its actual item tuple instead; no
            // whole mapping snapshot or user projection method is involved.
            let next = if matches!(value.mode, IteratorMode::ItemValue) {
                next.cast::<PyTuple>()?.get_item(1)?
            } else {
                next
            };
            let previous = {
                let mut state = value.state.try_borrow_mut().map_err(|_| {
                    errors::builtin_message::<PyRuntimeError>(
                        py,
                        "container acquisition was re-entered",
                    )
                })?;
                state.consumed += 1;
                state.current.replace(next.clone())
            };
            drop(previous);
            Ok(next)
        })
    }

    pub(crate) fn with_item(
        &self,
        index: usize,
        budget: Option<&dyn Checkpoint>,
        visit: impl FnOnce(PyResult<&Bound<'py, PyAny>>) -> PyResult<()>,
    ) -> PyResult<()> {
        match self {
            Self::List(value) => match value.get_item(index) {
                Ok(item) => visit(Ok(&item)),
                Err(error) => visit(Err(error)),
            },
            Self::Tuple(value) => match value.get_borrowed_item(index) {
                Ok(item) => visit(Ok(&item)),
                Err(error) => visit(Err(error)),
            },
            Self::Iterator(_) => match self.get(index, budget) {
                Ok(item) => visit(Ok(&item)),
                Err(error) => visit(Err(error)),
            },
        }
    }

    pub(crate) fn identity(&self) -> usize {
        match self {
            Self::List(value) => value.as_ptr() as usize,
            Self::Tuple(value) => value.as_ptr() as usize,
            Self::Iterator(value) => value.owner.as_ptr() as usize,
        }
    }
    pub(crate) fn py(&self) -> Python<'py> {
        match self {
            Self::List(value) => value.py(),
            Self::Tuple(value) => value.py(),
            Self::Iterator(value) => value.owner.py(),
        }
    }
}
