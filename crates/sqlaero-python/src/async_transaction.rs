#![deny(unsafe_code)]
//! A single-use scope. Only an acknowledged entry can transfer its cursor.
use crate::{
    async_connection::{AsyncConnection, Kind},
    async_cursor::Selection,
    errors,
};
use pyo3::{exceptions::PyTypeError, prelude::*};
use sqlaero_core::error::ClientErrorCode;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};

#[pyclass(frozen, name = "_AsyncTransaction", module = "sqlaero._sqlaero")]
pub(crate) struct Transaction {
    connection: Py<AsyncConnection>,
    selection: Selection,
    entry_ack: std::sync::Arc<AtomicBool>,
    exit_ack: std::sync::Arc<AtomicBool>,
    used: AtomicBool,
    owns: AtomicBool,
    cursor: Mutex<Option<Py<PyAny>>>,
}
impl Transaction {
    pub(crate) fn new(connection: Py<AsyncConnection>, selection: Selection) -> Self {
        Self {
            connection,
            selection,
            entry_ack: std::sync::Arc::default(),
            exit_ack: std::sync::Arc::default(),
            used: AtomicBool::default(),
            owns: AtomicBool::default(),
            cursor: Mutex::default(),
        }
    }
    fn release(&self) {
        if self.owns.swap(false, SeqCst) {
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
        slf.py()
            .import("sqlaero._async_bridge")?
            .call_method1("_transaction_enter", (slf,))
    }
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        _typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        _tb: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        slf.py().import("sqlaero._async_bridge")?.call_method1(
            "_transaction_exit",
            (slf, slf.get().connection.bind(slf.py()), value),
        )
    }
    fn _start(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let conn = self.connection.get();
        conn.check(py)?;
        conn.open(py)?;
        if self.used.swap(true, SeqCst) || conn.transaction_scope.swap(true, SeqCst) {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Cannot reuse or nest a managed transaction",
            ));
        }
        self.owns.store(true, SeqCst);
        self.selection
            .create(self.connection.bind(py), true)
            .inspect_err(|_| self.release())
    }
    fn _begin(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if !self.owns.load(SeqCst) {
            return Err(errors::internal_state(py, "Inactive transaction entry"));
        }
        self.connection
            .get()
            .managed_command(py, Kind::Begin, self.entry_ack.clone())
    }
    fn _end(&self, py: Python<'_>, commit: bool) -> PyResult<Py<PyAny>> {
        let kind = if commit { Kind::Commit } else { Kind::Rollback };
        self.connection
            .get()
            .managed_command(py, kind, self.exit_ack.clone())
    }
    fn _exit_confirmed(&self) -> bool {
        self.exit_ack.load(SeqCst)
    }
    fn _cleanup(
        &self,
        py: Python<'_>,
        primary: &Bound<'_, PyAny>,
        secondary: &Bound<'_, PyAny>,
        rollback: bool,
    ) {
        errors::additional(
            py,
            &PyErr::from_value(primary.clone()),
            PyErr::from_value(secondary.clone()),
            if rollback {
                "transaction.rollback"
            } else {
                "cursor.close"
            },
        );
    }
    fn _revoke(&self) {
        if self.entry_ack.load(SeqCst) {
            self.connection.get().retire();
        }
        self.release();
    }
    fn _claim(&self, py: Python<'_>, cursor: Py<PyAny>) -> PyResult<()> {
        self.connection.get().check(py)?;
        *self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cursor);
        Ok(())
    }
    fn _take(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.connection.get().check(py)?;
        self.cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "Transaction has no active cursor",
                )
            })
    }
    fn _release(&self) {
        self.release();
    }
    fn __repr__(&self) -> &'static str {
        "_AsyncTransaction()"
    }
    fn __reduce__(&self) -> PyResult<()> {
        Err(PyTypeError::new_err("cannot pickle a transaction"))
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
