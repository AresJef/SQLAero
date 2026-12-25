#![deny(unsafe_code)]
//! A single-use scope. Only connection-level transactions own a cursor.
use crate::{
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
        self.set_budget(budget);
        Ok(())
    }
    fn set_budget(&self, budget: IoBudget) {
        *self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(budget);
    }
    pub(crate) fn cap(&self, py: Python<'_>, budget: &mut IoBudget) -> PyResult<()> {
        let result = self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    fn release(&self) {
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
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_transaction_enter", (slf,))
    }
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        _typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        _tb: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1(
            "_transaction_exit",
            (slf, slf.get().connection.bind(slf.py()), value),
        )
    }
    fn _start(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let conn = self.connection.get();
        let enter_error = |error| errors::at(py, error, "transaction.enter");
        conn.check(py).map_err(enter_error)?;
        conn.open(py).map_err(enter_error)?;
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
            self.set_budget(budget);
            self.entering.store(true, SeqCst);
            Ok(target)
        })()
        .inspect_err(|_| {
            self.release();
            self.used.store(false, SeqCst);
        })
        .map_err(enter_error)
    }
    fn _begin(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if !self.entering.load(SeqCst) {
            return Err(errors::internal_state(py, "Inactive transaction entry"));
        }
        let operation = self.command(py, Kind::Begin, self.entry_outcome.clone())?;
        // The operation already owns the wire and cannot start until returned.
        // Keep siblings out after native settlement until this scope claims it.
        self.connection.get().entry_pending.store(true, SeqCst);
        Ok(operation)
    }
    fn _end(&self, py: Python<'_>, commit: bool) -> PyResult<Py<PyAny>> {
        self.exit_outcome.reset();
        let kind = if commit { Kind::Commit } else { Kind::Rollback };
        self.command(py, kind, self.exit_outcome.clone())
    }
    fn _can_rollback(&self, py: Python<'_>, primary: &Bound<'_, PyAny>) -> bool {
        let note = if self.connection.get().native.is_closed() {
            transaction::ROLLBACK_UNAVAILABLE
        } else if self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_none_or(|budget| budget.check().is_err())
        {
            self.connection.get().retire();
            "ROLLBACK was not attempted because the existing operation deadline expired."
        } else {
            return true;
        };
        errors::note(py, &PyErr::from_value(primary.clone()), note);
        false
    }
    fn _drain_failure(&self, py: Python<'_>, error: &Bound<'_, PyAny>) {
        let error = errors::at(py, PyErr::from_value(error.clone()), "transaction.drain");
        errors::note(py, &error, transaction::DRAIN_FAILED);
    }
    fn _busy(&self, py: Python<'_>, primary: &Bound<'_, PyAny>, commit: bool) {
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
    fn _confirmed(&self, py: Python<'_>, error: &Bound<'_, PyAny>, commit: bool) {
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
    fn _exit_confirmed(&self) -> bool {
        self.exit_outcome.confirmed()
    }
    fn _cleanup(
        &self,
        py: Python<'_>,
        primary: &Bound<'_, PyAny>,
        secondary: &Bound<'_, PyAny>,
        rollback: bool,
    ) {
        let error = PyErr::from_value(primary.clone());
        if rollback {
            let outcome = self.exit_outcome.get();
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
        errors::additional(
            py,
            &error,
            PyErr::from_value(secondary.clone()),
            if rollback {
                "transaction.rollback"
            } else {
                "transaction.drain"
            },
        );
    }
    fn _revoke(&self, cancelled: bool) {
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
    fn _claim(&self, py: Python<'_>, cursor: Py<PyAny>) -> PyResult<()> {
        self.connection.get().check(py)?;
        let old = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(cursor);
        drop(old);
        self.claimed();
        Ok(())
    }
    fn _take(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.connection.get().check(py)?;
        if self.selection.is_none() {
            self.reset_budget(py).inspect_err(|_| self.__clear__())?;
            return Ok(py.None());
        }
        let cursor = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    fn _release(&self) {
        self.release();
    }
    fn __repr__(&self) -> &'static str {
        "_AsyncTransaction()"
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "cannot pickle a transaction")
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
