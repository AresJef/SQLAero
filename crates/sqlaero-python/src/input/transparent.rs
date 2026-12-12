//! Owned, iterative source transparency; targets never inspect Enum classes.

use super::ScalarTypes;
use crate::control::{Checkpoint, callback};
use crate::errors;
use pyo3::prelude::*;
use std::collections::HashSet;

/// One value position with retained transparent owners, not a parameter row.
/// Owners prevent identity reuse while later payload protocols are evaluated.
pub(crate) struct Value<'py> {
    owners: Vec<Bound<'py, PyAny>>,
    identities: HashSet<usize>,
    payload: Bound<'py, PyAny>,
    cycle: Option<bool>,
}

impl<'py> Value<'py> {
    pub(crate) fn payload(&self) -> &Bound<'py, PyAny> {
        &self.payload
    }

    pub(crate) fn len(&self) -> usize {
        self.owners.len()
    }

    /// Consume identities in bounded windows. The caller pre-reserves its
    /// native ancestry storage and restores its old length on failure. The
    /// consumer stores a copied address; it never calls Python or retains a
    /// raw view. This preserves Vec/SmallVec storage chosen by each caller.
    pub(crate) fn for_each_identity(
        &self,
        budget: Option<&dyn Checkpoint>,
        mut consume: impl FnMut(usize),
    ) -> PyResult<()> {
        let py = self.payload.py();
        for owners in self.owners.chunks(256) {
            crate::control::bytes(py, budget, owners.len() * size_of::<usize>())?;
            for owner in owners {
                consume(owner.as_ptr() as usize);
            }
        }
        Ok(())
    }

    pub(crate) fn intersects(
        &self,
        active: &[usize],
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<bool> {
        if self.cycle.is_some() {
            return Ok(true);
        }
        for chunk in active.chunks(256) {
            crate::control::checkpoint(self.payload.py(), budget)?;
            if chunk
                .iter()
                .any(|identity| self.identities.contains(identity))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Shallow container checks remain direct; transparent chains can be much
/// longer and must not hide an unbounded identity scan between checkpoints.
pub(crate) fn contains(
    py: Python<'_>,
    active: &[usize],
    identity: usize,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<bool> {
    if active.len() <= 256 {
        return Ok(active.contains(&identity));
    }
    for chunk in active.chunks(256) {
        crate::control::checkpoint(py, budget)?;
        if chunk.contains(&identity) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone, Copy)]
pub(crate) struct UnwrapPolicy {
    pub(crate) stop_at_sequence: bool,
    pub(crate) provider_source_precedes_enum: bool,
    pub(crate) unwrap_numpy_object: bool,
}

pub(crate) fn read_object<'py>(
    owner: &Bound<'py, PyAny>,
    value: &Bound<'py, PyAny>,
    types: &ScalarTypes,
    active: &[usize],
    budget: &dyn Checkpoint,
    policy: UnwrapPolicy,
    cycle: impl Fn(Python<'_>, bool) -> PyErr,
) -> PyResult<Value<'py>> {
    let chain = read(value, types, budget, policy, Some(owner), active)?;
    if let Some(is_enum) = chain.cycle {
        return Err(cycle(value.py(), is_enum));
    }
    Ok(chain)
}

pub(super) fn read<'py>(
    root: &Bound<'py, PyAny>,
    types: &ScalarTypes,
    budget: &dyn Checkpoint,
    policy: UnwrapPolicy,
    owner: Option<&Bound<'py, PyAny>>,
    active: &[usize],
) -> PyResult<Value<'py>> {
    let py = root.py();
    let mut chain = Value {
        owners: Vec::new(),
        identities: HashSet::new(),
        payload: root.clone(),
        cycle: None,
    };
    if let Some(owner) = owner
        && !contains(py, active, owner.as_ptr() as usize, Some(budget))?
    {
        chain.retain(owner.clone())?;
    }
    let mut numpy = None;
    let mut enum_payload = false;
    loop {
        let value = &chain.payload;
        let id = value.as_ptr() as usize;
        if chain.identities.contains(&id) || contains(py, active, id, Some(budget))? {
            chain.cycle = Some(enum_payload && types.enum_type(value, Some(budget))?.is_some());
            break;
        }
        if super::primitive::read(value)?.is_some()
            || super::scalar_source::precedes_providers(types, value)?
            || (policy.stop_at_sequence && super::sequence::kind(value, types).is_some())
        {
            break;
        }
        crate::control::check(py, budget)?;
        if numpy.is_none() && (policy.provider_source_precedes_enum || policy.unwrap_numpy_object) {
            numpy = Some(types.numpy_types(py, Some(budget))?);
        }
        let arrays = numpy.as_ref().and_then(Option::as_deref);
        enum_payload = types.enum_type(value, Some(budget))?.is_some();
        let next = if enum_payload {
            // Non-member Object layers still drain iteratively. Only a real
            // member could lose its provider storage by following _value_.
            if policy.provider_source_precedes_enum
                && super::source::recognizes(value, types, arrays, budget)?
            {
                break;
            }
            if super::scalar_source::provider_or_subclass_precedes_enum(types, value, budget)? {
                break;
            }
            callback(py, Some(budget), || {
                super::attribute::instance_item(value, "_value_")?.ok_or_else(|| {
                    errors::builtin_message::<pyo3::exceptions::PyTypeError>(
                        py,
                        "Enum's actual member dictionary has no _value_ storage",
                    )
                })
            })?
        } else if policy.unwrap_numpy_object
            && let Some(api) = arrays
        {
            let Some(next) = api.object_scalar(value, budget)? else {
                break;
            };
            next
        } else {
            break;
        };
        let previous = std::mem::replace(&mut chain.payload, next);
        chain.retain(previous)?;
    }
    Ok(chain)
}

impl<'py> Value<'py> {
    fn retain(&mut self, owner: Bound<'py, PyAny>) -> PyResult<()> {
        self.identities
            .try_reserve(1)
            .map_err(|_| errors::memory_error(owner.py()))?;
        self.owners
            .try_reserve(1)
            .map_err(|_| errors::memory_error(owner.py()))?;
        self.identities.insert(owner.as_ptr() as usize);
        self.owners.push(owner);
        Ok(())
    }
}
