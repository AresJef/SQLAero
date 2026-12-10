//! Retain the current MySQL row for packet rollover and session re-encoding.

use super::sequence::{self, Forward, Kind, Sequence};
use super::{ScalarTypes, dict};
use crate::control::{Checkpoint, callback};
use crate::errors;
use pyo3::exceptions::{PyIndexError, PyRuntimeError};
use pyo3::prelude::*;
use pyo3::types::{PyIterator, PyList, PyTuple};
use std::cell::RefCell;

/// Positional input with a retained item for the MySQL row consumer.
pub(crate) enum RolloverSequence<'py> {
    List(Bound<'py, PyList>),
    Tuple(Bound<'py, PyTuple>),
    Iterator(Box<Retained<'py>>),
}

enum Acquire<'py> {
    Current(Option<Bound<'py, PyAny>>),
    Next(Option<Bound<'py, PyIterator>>),
    Outside,
}

struct State<'py> {
    iterator: Option<Bound<'py, PyIterator>>,
    consumed: usize,
    current: Option<Bound<'py, PyAny>>,
}

/// Iterator ownership and the item available for one rollover read.
pub(crate) struct Retained<'py> {
    owner: Bound<'py, PyAny>,
    length: usize,
    item_values: bool,
    state: RefCell<State<'py>>,
}

impl<'py> RolloverSequence<'py> {
    /// Prepare a known row using its canonical positional access.
    pub(crate) fn from(
        value: &Bound<'py, PyAny>,
        types: &ScalarTypes,
        active: &[usize],
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<Self>> {
        if let Some(sequence) = Sequence::plain(value)? {
            return Ok(Some(match sequence {
                Sequence::List(list) => Self::List(list),
                Sequence::Tuple(tuple) => Self::Tuple(tuple),
                Sequence::Iterator(forward) => Self::from_forward(forward, false)?,
            }));
        }
        let Some(kind) = sequence::kind(value, types) else {
            return Ok(None);
        };
        sequence::check_cycle(value, active, budget)?;
        if kind == Kind::Dict {
            return Self::from_forward(types.dicts.values(value, budget)?, false).map(Some);
        }
        Ok(Some(
            match types.sequences.prepare(value, kind, budget)? {
                Sequence::List(list) => Self::List(list),
                Sequence::Tuple(tuple) => Self::Tuple(tuple),
                Sequence::Iterator(forward) => Self::from_forward(forward, kind == Kind::Items)?,
            },
        ))
    }

    /// Adapt a prepared forward iterator without reopening its Python source.
    pub(crate) fn from_forward(forward: Forward<'py>, item_values: bool) -> PyResult<Self> {
        let Forward {
            owner,
            length,
            iterator,
            ..
        } = forward;
        Ok(Self::Iterator(crate::py_util::boxed(
            owner.py(),
            Retained {
                owner,
                length,
                item_values,
                state: RefCell::new(State {
                    iterator: Some(iterator),
                    consumed: 0,
                    current: None,
                }),
            },
        )?))
    }

    /// Return the current width or the original iterator length.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::List(value) => value.len(),
            Self::Tuple(value) => value.len(),
            Self::Iterator(value) => value.length,
        }
    }

    /// Acquire a positional item or reread the currently retained item.
    #[inline]
    pub(crate) fn row_item(
        &self,
        index: usize,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.map_row_item(index, budget, |value| value, |_| None)
    }

    /// Borrow immutable tuple storage where the row owner outlives binding.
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
            Self::Iterator(value) => value.get(index, budget)?,
        };
        Ok(own(item))
    }

    /// Identify the original owner for MySQL cycle detection.
    pub(crate) fn identity(&self) -> usize {
        self.owner().as_ptr() as usize
    }

    /// Return the owner retained throughout MySQL row binding.
    pub(crate) fn owner(&self) -> &Bound<'py, PyAny> {
        match self {
            Self::List(value) => value.as_any(),
            Self::Tuple(value) => value.as_any(),
            Self::Iterator(value) => &value.owner,
        }
    }
}

impl<'py> Retained<'py> {
    fn get(&self, index: usize, budget: Option<&dyn Checkpoint>) -> PyResult<Bound<'py, PyAny>> {
        let py = self.owner.py();
        callback(py, budget, || {
            let prepared = {
                let mut state = self.state.try_borrow_mut().map_err(|_| {
                    errors::builtin_message::<PyRuntimeError>(
                        py,
                        "container acquisition was re-entered",
                    )
                })?;
                if state.consumed != 0 && index == state.consumed - 1 {
                    Acquire::Current(state.current.take())
                } else if index != state.consumed || index >= self.length {
                    Acquire::Outside
                } else {
                    Acquire::Next(state.iterator.take())
                }
            };
            // Exception construction also happens after the state borrow ends.
            let mut iterator = match prepared {
                Acquire::Current(value) => {
                    let value = value.ok_or_else(|| {
                        errors::builtin_message::<PyIndexError>(
                            py,
                            "current container item is unavailable",
                        )
                    })?;
                    // Cloning a live reference only increments its count.
                    // Restore the retained value before the callback recheck.
                    let result = value.clone();
                    self.replace_current(value, false)?;
                    return Ok(result);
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
                let mut state = self.state.try_borrow_mut().map_err(|_| {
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
            let next = if self.item_values {
                dict::item_value(&next)?
            } else {
                next
            };
            self.replace_current(next.clone(), true)?;
            Ok(next)
        })
    }

    fn replace_current(&self, item: Bound<'py, PyAny>, advance: bool) -> PyResult<()> {
        let previous = {
            let mut state = self.state.try_borrow_mut().map_err(|_| {
                errors::builtin_message::<PyRuntimeError>(
                    self.owner.py(),
                    "container acquisition was re-entered",
                )
            })?;
            state.consumed += usize::from(advance);
            state.current.replace(item)
        };
        drop(previous);
        Ok(())
    }
}
