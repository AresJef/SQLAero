//! Canonical dictionary and view access without target policy.

use super::control::{Checkpoint, callback};
use super::sequence::{Forward, Kind};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyTuple};

/// Storage facts observed before any entry is read.
pub(super) struct DictFacts {
    pub len: usize,
    pub exact_dict: bool,
}

/// Owned references from one canonical dictionary entry.
pub(super) struct DictEntry<'py> {
    pub key: Bound<'py, PyAny>,
    pub value: Bound<'py, PyAny>,
    pub exact_str_key: bool,
}

/// Interpreter-owned descriptors bypass dictionary subclass overrides.
pub(crate) struct DictTypes {
    values: Py<PyAny>,
    items: Py<PyAny>,
}

impl DictTypes {
    /// Resolve unbound dictionary descriptors for this interpreter.
    pub(super) fn new(py: Python<'_>) -> PyResult<Self> {
        let dict = py.get_type::<PyDict>();
        Ok(Self {
            values: dict.getattr(c"values")?.unbind(),
            items: dict.getattr(c"items")?.unbind(),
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

    /// Visit dictionary entries with their original keys and values.
    pub(super) fn visit_entries<'py, T>(
        &self,
        source: &Bound<'py, PyAny>,
        budget: Option<&dyn Checkpoint>,
        begin: impl FnOnce(DictFacts) -> T,
        mut visit: impl FnMut(&mut T, usize, PyResult<DictEntry<'py>>) -> PyResult<()>,
    ) -> PyResult<Option<Forward<'py>>> {
        let py = source.py();
        let dict = source.cast::<PyDict>()?;
        let (facts, iterator) = callback(py, budget, || {
            let facts = DictFacts {
                len: dict.len(),
                exact_dict: source.is_exact_instance_of::<PyDict>(),
            };
            let iterator = if facts.len == 0 {
                None
            } else {
                let items = self.items.bind(py).call1((source,))?;
                Some(items.try_iter()?)
            };
            Ok((facts, iterator))
        })?;
        let length = facts.len;
        let mut state = begin(facts);
        let Some(iterator) = iterator else {
            return Ok(None);
        };
        let mut forward = Forward::new(source, length, iterator);
        for index in 0..length {
            let entry = (|| {
                if index.is_multiple_of(256) {
                    super::checkpoint(py, budget)?;
                }
                let pair = forward.next(budget)?.cast::<PyTuple>()?;
                let key = pair.get_item(0)?;
                Ok(DictEntry {
                    exact_str_key: key.is_exact_instance_of::<PyString>(),
                    key,
                    value: pair.get_item(1)?,
                })
            })();
            visit(&mut state, index, entry)?;
        }
        if let Err(error) = forward.check_length() {
            visit(&mut state, length, Err(error))?;
        }
        Ok(Some(forward))
    }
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
pub(super) fn item_value<'py>(item: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    item.cast::<PyTuple>()?.get_item(1)
}
