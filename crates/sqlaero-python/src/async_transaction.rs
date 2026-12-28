#![deny(unsafe_code)]
//! A single-use scope. Only connection-level transactions own a cursor.
use crate::{
    async_bridge::{self, Step},
    async_connection::{AsyncConnection, ControlOutcome, Kind},
    async_cursor::Selection,
    connection::FailureOutcome,
    errors, transaction,
};
use pyo3::prelude::*;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::transport::deadline::IoBudget;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};

/// Single-use managed transaction yielding the selected asynchronous cursor.
#[pyclass(frozen, name = "_AsyncTransaction", module = "sqlaero._sqlaero")]
pub(crate) struct Transaction {
    connection: Py<AsyncConnection>,
    selection: Option<Selection>,
    entry_outcome: Arc<ControlOutcome>,
    exit_outcome: Arc<ControlOutcome>,
    entering: AtomicBool,
    used: AtomicBool,
    owns: AtomicBool,
    deadline: Mutex<Option<IoBudget>>,
    cursor: Mutex<Option<Py<PyAny>>>,
}
impl Transaction {
    pub(crate) fn new(connection: Py<AsyncConnection>, selection: Option<Selection>) -> Self {
        Self {
            connection,
            selection,
            entry_outcome: Arc::default(),
            exit_outcome: Arc::default(),
            entering: AtomicBool::default(),
            used: AtomicBool::default(),
            owns: AtomicBool::default(),
            deadline: Mutex::default(),
            cursor: Mutex::default(),
        }
    }
    fn reset_budget(&self, py: Python<'_>) -> PyResult<()> {
        let budget = self.connection.get().runtime(py)?.timeouts.operation();
        self.set_budget(py, budget)?;
        Ok(())
    }
    fn poisoned<T>(&self, py: Python<'_>, poison: std::sync::PoisonError<T>) -> PyErr {
        drop(poison);
        self.connection.get().retire();
        errors::internal_state(py, "transaction state is poisoned")
    }
    fn set_budget(&self, py: Python<'_>, budget: IoBudget) -> PyResult<()> {
        *self
            .deadline
            .lock()
            .map_err(|poison| self.poisoned(py, poison))? = Some(budget);
        Ok(())
    }
    pub(crate) fn cap(&self, py: Python<'_>, budget: &mut IoBudget) -> PyResult<()> {
        let result = self
            .deadline
            .lock()
            .map_err(|poison| self.poisoned(py, poison))?
            .as_ref()
            .map(|deadline| budget.cap_total(deadline));
        result
            .ok_or_else(|| errors::internal_state(py, "Missing transaction budget"))?
            .map_err(|e| errors::timeout(py, e))
    }
    fn command(
        &self,
        py: Python<'_>,
        kind: Kind,
        outcome: Arc<ControlOutcome>,
    ) -> PyResult<Py<PyAny>> {
        let mut budget = self.connection.get().runtime(py)?.timeouts.operation();
        self.cap(py, &mut budget).map_err(|error| {
            errors::note(
                py,
                &error,
                "The transaction control was not sent because its original deadline expired.",
            );
            errors::at(py, error, kind.managed_stage())
        })?;
        self.connection
            .get()
            .managed_command(py, kind, outcome, &budget)
    }
    pub(crate) fn claimed(&self) {
        if self.entering.swap(false, SeqCst) {
            self.connection.get().entry_pending.store(false, SeqCst);
        }
    }
    pub(crate) fn release(&self) {
        if self.owns.swap(false, SeqCst) {
            self.claimed();
            self.connection.get().transaction_scope.store(false, SeqCst);
        }
    }
}
impl Drop for Transaction {
    fn drop(&mut self) {
        self.__clear__();
    }
}
#[pymethods]
impl Transaction {
    /// Begin the managed transaction and return its cursor.
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        enter(slf)
    }
    /// Commit on success or roll back on ordinary errors. Cancellation skips network cleanup.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        traceback: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = (typ, traceback);
        exit(slf, value)
    }
    #[cfg(feature = "internal-probes")]
    fn _revoke(&self, cancelled: bool) {
        self.revoke(cancelled);
    }
    fn __repr__(&self) -> &'static str {
        "_AsyncTransaction()"
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "_AsyncTransaction objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }
    fn __traverse__(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.connection)?;
        visit.call(
            self.cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref(),
        )
    }
    fn __clear__(&self) {
        if self.owns.load(SeqCst) {
            self.connection.get().retire();
        }
        self.release();
        let old = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(old);
    }
}

impl Transaction {
    fn start_entry(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let conn = self.connection.get();
        let enter_error = |error| errors::at(py, error, "transaction.enter");
        conn.check(py).map_err(enter_error)?;
        conn.open(py).map_err(enter_error)?;
        conn.check_entry(py).map_err(enter_error)?;
        conn.native
            .observe_command()
            .map_err(|error| enter_error(errors::access(py, error)))?;
        let reused = self.used.swap(true, SeqCst);
        if reused || conn.transaction_scope.swap(true, SeqCst) {
            if !reused {
                self.used.store(false, SeqCst);
            }
            return Err(enter_error(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Cannot reuse or nest a managed transaction",
            )));
        }
        self.owns.store(true, SeqCst);
        (|| {
            let budget = conn.runtime(py)?.timeouts.operation();
            let target = match &self.selection {
                Some(selection) => selection.create(self.connection.bind(py), true)?,
                None => self.connection.clone_ref(py).into_any(),
            };
            conn.open(py)?;
            crate::control::check(py, &budget)?;
            self.set_budget(py, budget)?;
            self.entering.store(true, SeqCst);
            Ok(target)
        })()
        .inspect_err(|_| {
            self.release();
            self.used.store(false, SeqCst);
        })
        .map_err(enter_error)
    }
    fn begin_entry(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if !self.entering.load(SeqCst) {
            return Err(errors::internal_state(py, "Inactive transaction entry"));
        }
        let operation = self.command(py, Kind::Begin, self.entry_outcome.clone())?;
        // The operation already owns the wire and cannot start until returned.
        // Keep siblings out after native settlement until this scope claims it.
        self.connection.get().entry_pending.store(true, SeqCst);
        Ok(operation)
    }
    fn end_command(&self, py: Python<'_>, commit: bool) -> PyResult<Py<PyAny>> {
        self.exit_outcome.reset().map_err(|error| {
            self.connection.get().retire();
            errors::wire(py, error)
        })?;
        let kind = if commit { Kind::Commit } else { Kind::Rollback };
        self.command(py, kind, self.exit_outcome.clone())
    }
    fn can_rollback(&self, py: Python<'_>, primary: &Bound<'_, PyAny>) -> PyResult<bool> {
        let note = if self.connection.get().native.is_closed() {
            transaction::ROLLBACK_UNAVAILABLE
        } else if self
            .deadline
            .lock()
            .map_err(|poison| self.poisoned(py, poison))?
            .as_ref()
            .is_none_or(|budget| budget.check().is_err())
        {
            self.connection.get().retire();
            "ROLLBACK was not attempted because the existing operation deadline expired."
        } else {
            return Ok(true);
        };
        errors::note(py, &PyErr::from_value(primary.clone()), note);
        Ok(false)
    }
    fn drain_failure(&self, py: Python<'_>, error: &Bound<'_, PyAny>) {
        let error = errors::at(py, PyErr::from_value(error.clone()), "transaction.drain");
        errors::note(py, &error, transaction::DRAIN_FAILED);
    }
    fn busy(&self, py: Python<'_>, primary: &Bound<'_, PyAny>, commit: bool) {
        let primary = PyErr::from_value(primary.clone());
        if commit {
            let _ = errors::at(py, primary.clone_ref(py), "transaction.exit");
        }
        let action = if commit { "COMMIT" } else { "ROLLBACK" };
        let cleanup = if self.selection.is_some() {
            "The scope cursor was retired without cancelling the in-flight operation."
        } else {
            "The pool transaction did not cancel the in-flight operation."
        };
        errors::note_format(
            py,
            &primary,
            format_args!(
                "{action} was not attempted because the connection or cursor was busy. No transaction-control command was sent by this exit. {cleanup}"
            ),
        );
    }
    pub(crate) fn confirmed(&self, py: Python<'_>, error: &Bound<'_, PyAny>, commit: bool) {
        errors::note(
            py,
            &PyErr::from_value(error.clone()),
            if commit {
                transaction::COMMIT_CONFIRMED
            } else {
                transaction::ROLLBACK_CONFIRMED
            },
        );
    }
    pub(crate) fn exit_confirmed(&self) -> bool {
        self.exit_outcome.confirmed()
    }
    fn cleanup(
        &self,
        py: Python<'_>,
        primary: &Bound<'_, PyAny>,
        secondary: &Bound<'_, PyAny>,
        rollback: bool,
    ) -> PyResult<()> {
        let error = PyErr::from_value(primary.clone());
        if rollback {
            let outcome = self.exit_outcome.get().map_err(|error| {
                self.connection.get().retire();
                errors::wire(py, error)
            })?;
            if matches!(outcome, FailureOutcome::NotSent)
                && secondary.is_instance_of::<errors::InterfaceBusyError>()
            {
                errors::note(
                    py,
                    &error,
                    "ROLLBACK was not attempted because the connection or cursor was busy. No rollback request was sent. The in-flight operation was not cancelled.",
                );
            } else if !outcome.unknown() || !primary.is(secondary) {
                transaction::note_rollback_failure(py, &error, outcome);
            }
        }
        errors::record_additional(
            py,
            &error,
            PyErr::from_value(secondary.clone()),
            if rollback {
                "transaction.rollback"
            } else {
                "transaction.drain"
            },
            true,
        )
    }
    pub(crate) fn revoke(&self, cancelled: bool) {
        // Revocation belongs only to this single-use entry. A claimed or
        // previously revoked scope has no authority over a newer operation.
        if !self.entering.swap(false, SeqCst) {
            return;
        }
        let conn = self.connection.get();
        if self.entry_outcome.confirmed() {
            conn.native.retire();
            if cancelled {
                conn.cancel_closed();
            }
        }
        conn.entry_pending.store(false, SeqCst);
        self.release();
    }
    fn claim(&self, py: Python<'_>, cursor: Py<PyAny>) -> PyResult<()> {
        self.connection.get().check(py)?;
        let old = self
            .cursor
            .lock()
            .map_err(|poison| self.poisoned(py, poison))?
            .replace(cursor);
        drop(old);
        self.claimed();
        Ok(())
    }
    fn take(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.connection.get().check(py)?;
        if self.selection.is_none() {
            self.reset_budget(py).inspect_err(|_| self.__clear__())?;
            return Ok(py.None());
        }
        let cursor = self
            .cursor
            .lock()
            .map_err(|poison| self.poisoned(py, poison))?
            .take();
        let cursor = cursor.ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::SessionState,
                "Transaction has no active cursor",
            )
        })?;
        self.reset_budget(py).inspect_err(|_| self.__clear__())?;
        Ok(cursor)
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Enter,
    Claim,
    Exit,
    Drain,
    Commit,
    Rollback,
}
struct TransactionFlow {
    scope: Py<Transaction>,
    phase: Phase,
    target: Option<Py<PyAny>>,
    primary: Option<Py<PyAny>>,
    business: bool,
}
async_bridge::stepper!(TransactionStep, TransactionFlow, scope, target, primary);
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<TransactionStep>(py)?;
    Ok(())
}
pub(crate) fn enter<'py>(scope: &Bound<'py, Transaction>) -> PyResult<Bound<'py, PyAny>> {
    TransactionFlow {
        scope: scope.clone().unbind(),
        phase: Phase::Enter,
        target: None,
        primary: None,
        business: false,
    }
    .drive(scope.py())
}
pub(crate) fn exit<'py>(
    scope: &Bound<'py, Transaction>,
    value: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    TransactionFlow {
        scope: scope.clone().unbind(),
        phase: Phase::Exit,
        target: None,
        primary: (!value.is_none()).then(|| value.clone().unbind()),
        business: !value.is_none(),
    }
    .drive(scope.py())
}
impl TransactionFlow {
    fn advance(&mut self, py: Python<'_>, _reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        let scope = self.scope.get();
        if self.phase == Phase::Enter {
            self.target = Some(scope.start_entry(py)?);
            self.phase = Phase::Claim;
            return scope
                .begin_entry(py)
                .map(|operation| (false, operation))
                .inspect_err(|error| {
                    scope.revoke(async_bridge::cancelled(error.value(py).as_any()))
                });
        }
        if self.phase == Phase::Claim {
            return (|| {
                if let Some(error) = error {
                    return Err(error);
                }
                let target = self
                    .target
                    .take()
                    .ok_or_else(|| errors::internal_state(py, "Missing transaction target"))?;
                if scope.selection.is_some() {
                    scope.claim(py, target.clone_ref(py))?;
                }
                Ok((true, target))
            })()
            .inspect_err(|error| scope.revoke(async_bridge::cancelled(error.value(py).as_any())));
        }
        if self.phase == Phase::Exit {
            let cursor = scope.take(py)?;
            self.target = (!cursor.is_none(py)).then_some(cursor);
        }
        let result = self.resume(py, error);
        if !matches!(result, Ok((false, _))) {
            self.scope.get().release();
        }
        result
    }
    fn resume(&mut self, py: Python<'_>, mut error: Option<PyErr>) -> Step {
        let scope = self.scope.get();
        let conn = scope.connection.get();
        let cursor = self.target.as_ref().map(|c| c.bind(py));
        if self.phase == Phase::Exit {
            if self
                .primary
                .as_ref()
                .is_some_and(|v| async_bridge::cancelled(v.bind(py)))
            {
                if let Some(cursor) = cursor {
                    crate::async_cursor::revoke(cursor, true)?;
                } else {
                    conn.abandon(true);
                }
                return Ok((true, py.None()));
            }
            self.phase = Phase::Drain;
            if let Some(cursor) = cursor {
                match crate::async_cursor::drain(cursor, self.scope.bind(py)) {
                    Ok(work) => return async_bridge::wait(work),
                    Err(e) => error = Some(e),
                }
            }
        }
        loop {
            if let Some(failure) = error.take() {
                let value = failure.value(py).as_any();
                // Closing a nested coroutine cannot schedule another await.
                // Preserve the interrupted rollback fact on the business error.
                if failure.is_instance_of::<pyo3::exceptions::PyGeneratorExit>(py) {
                    if self.phase == Phase::Rollback
                        && let Some(primary) = &self.primary
                    {
                        scope
                            .cleanup(py, primary.bind(py), value, true)
                            .inspect_err(|_| conn.retire())?;
                    }
                    if !scope.exit_confirmed() {
                        conn.retire();
                    }
                    return Err(failure);
                }
                if async_bridge::cancelled(value) {
                    if let Some(cursor) = cursor
                        && (self.phase == Phase::Drain || !scope.exit_confirmed())
                    {
                        crate::async_cursor::revoke(cursor, true)?;
                    }
                    conn.abandon(true);
                    return Err(failure);
                }
                if !failure.is_instance_of::<pyo3::exceptions::PyException>(py) {
                    if self.phase == Phase::Drain || !scope.exit_confirmed() {
                        conn.retire();
                        conn.abandon(false);
                        if let Some(cursor) = cursor {
                            crate::async_cursor::revoke(cursor, false)?;
                        }
                    } else {
                        scope.confirmed(py, value, self.phase == Phase::Commit);
                    }
                    return Err(failure);
                }
                let busy = value.is_instance_of::<errors::InterfaceBusyError>();
                match self.phase {
                    Phase::Drain => {
                        if let Some(cursor) = cursor {
                            crate::async_cursor::revoke(cursor, false)?;
                        }
                        if let Some(primary) = &self.primary {
                            scope
                                .cleanup(py, primary.bind(py), value, false)
                                .inspect_err(|_| conn.retire())?;
                        } else {
                            if !busy {
                                scope.drain_failure(py, value);
                            }
                            self.primary = Some(value.clone().unbind());
                        }
                        if busy {
                            scope.busy(
                                py,
                                self.primary.as_ref().map_or(value, |p| p.bind(py)),
                                !self.business,
                            );
                            break;
                        }
                    }
                    Phase::Commit => {
                        if scope.exit_confirmed() {
                            scope.confirmed(py, value, true);
                            return Err(failure);
                        }
                        if busy {
                            scope.busy(py, value, true);
                            return Err(failure);
                        }
                        self.primary = Some(value.clone().unbind());
                    }
                    Phase::Rollback => {
                        if !scope.exit_confirmed() && !busy {
                            conn.retire();
                        }
                        if let Some(primary) = &self.primary {
                            scope
                                .cleanup(py, primary.bind(py), value, true)
                                .inspect_err(|_| conn.retire())?;
                        }
                        break;
                    }
                    _ => return Err(failure),
                }
            } else if self.phase == Phase::Commit {
                return Ok((true, py.None()));
            } else if self.phase == Phase::Rollback {
                if let Some(primary) = &self.primary {
                    scope.confirmed(py, primary.bind(py), false);
                }
                break;
            }
            if let Some(primary) = &self.primary
                && !scope.can_rollback(py, primary.bind(py))?
            {
                break;
            }
            let commit = self.primary.is_none();
            self.phase = if commit {
                Phase::Commit
            } else {
                Phase::Rollback
            };
            match scope
                .end_command(py, commit)
                .map(|operation| (false, operation))
            {
                Ok(step) => return Ok(step),
                Err(e) => error = Some(e),
            }
        }
        if !self.business
            && let Some(primary) = self.primary.take()
        {
            return Err(PyErr::from_value(primary.into_bound(py)));
        }
        Ok((true, py.None()))
    }
}
