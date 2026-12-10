//! Shared checks and work accounting at the attached Python boundary.

use crate::errors;
use pyo3::prelude::*;
use sqlaero_core::transport::deadline::IoBudget;
use std::cell::Cell;

/// A borrowed input-control boundary, never another clock or state registry.
/// It stays at the attached Python boundary and is not sent to a native worker.
pub(crate) trait Checkpoint {
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()>;

    /// Legacy single-value callers remain safe without an aggregate view.
    fn bytes(&self, py: Python<'_>, _amount: usize) -> PyResult<()> {
        self.checkpoint(py)
    }
}

impl Checkpoint for IoBudget {
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        py.check_signals()?;
        self.check().map_err(|error| errors::timeout(py, error))
    }
}

/// A view of the original budget and the calling operation's actual owners.
/// The validator only reads existing authority; no cached open-state is kept.
pub(crate) struct Control<'a> {
    parent: Option<&'a dyn Checkpoint>,
    validate: Option<&'a dyn Fn() -> PyResult<()>>,
    bytes: Cell<usize>,
}

impl<'a> Control<'a> {
    pub(crate) fn new(budget: &'a IoBudget, validate: &'a dyn Fn() -> PyResult<()>) -> Self {
        Self {
            parent: Some(budget),
            validate: Some(validate),
            bytes: Cell::new(0),
        }
    }

    /// Local traversal accounting borrows the same authority and never starts
    /// another deadline, including when the parent already validates owners.
    pub(crate) fn local(parent: &'a dyn Checkpoint) -> Self {
        Self {
            parent: Some(parent),
            validate: None,
            bytes: Cell::new(0),
        }
    }

    /// Standalone JSON has signal/work control without a connection or clock.
    pub(crate) fn unlimited() -> Self {
        Self {
            parent: None,
            validate: None,
            bytes: Cell::new(0),
        }
    }
}

impl Checkpoint for Control<'_> {
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        self.bytes.set(0);
        match self.parent {
            Some(parent) => parent.checkpoint(py)?,
            None => py.check_signals()?,
        }
        if let Some(validate) = self.validate {
            validate()?;
        }
        Ok(())
    }

    fn bytes(&self, py: Python<'_>, amount: usize) -> PyResult<()> {
        let used = self.bytes.get().saturating_add(amount);
        self.bytes.set(used);
        if used >= 16 * 1024 {
            self.checkpoint(py)?;
        }
        Ok(())
    }
}

/// Tiny leaves retain the caller's existing node-work bound. Medium leaves
/// additionally charge bytes, preventing many sub-window values from hiding a
/// large scan/copy interval. Long leaves retain their own fragment checkpoints.
pub(crate) fn bytes(
    py: Python<'_>,
    control: Option<&dyn Checkpoint>,
    amount: usize,
) -> PyResult<()> {
    if amount < 256 {
        return Ok(());
    }
    match control {
        Some(control) => control.bytes(py, amount),
        None => py.check_signals(),
    }
}

/// Check entry, run one approved protocol, then recheck before consuming it.
/// The actual callback exception wins and is propagated unchanged; a success
/// cannot hide a retired owner or an expired original operation deadline.
pub(crate) fn callback<T>(
    py: Python<'_>,
    control: Option<&dyn Checkpoint>,
    invoke: impl FnOnce() -> PyResult<T>,
) -> PyResult<T> {
    // An earlier owner's release can itself run Python finalizers after its
    // last explicit protocol returned. Never enter a later protocol relying on
    // that older success check. Ordinary scalar reads do not use this helper.
    checkpoint(py, control)?;
    let value = invoke()?;
    checkpoint(py, control)?;
    Ok(value)
}

pub(crate) const WORK_BYTES: usize = 256 * 1024;

/// Check the original whole-operation budget and actual pending Python signal.
// Keep the Python-error path out of the recursive value visitor's stack frame.
// This boundary remains checked at every existing signal/deadline checkpoint.
#[inline(never)]
pub(crate) fn check(py: Python<'_>, budget: &dyn Checkpoint) -> PyResult<()> {
    budget.checkpoint(py)
}
pub(crate) fn checkpoint(py: Python<'_>, budget: Option<&dyn Checkpoint>) -> PyResult<()> {
    match budget {
        Some(budget) => check(py, budget),
        None => py.check_signals(),
    }
}
