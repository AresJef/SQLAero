//! One managed transaction scope without holding the wire during user code.

#![deny(unsafe_code)]

use crate::{
    connection::{Connection, ControlAttempt, FailureOutcome, OpError},
    cursor::{CursorCore, CursorHandle},
    errors,
};
use pyo3::prelude::*;
use sqlaero_core::{
    error::ClientErrorCode, protocol::StatusFlags, session::shared::CommandLease,
    transport::deadline::IoBudget,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Internal context manager returned by Connection.transaction(). It owns only
/// its local scope and newly created Cursor, never the user's other Cursors.
#[pyclass(frozen, name = "_Transaction", module = "sqlaero._sqlaero")]
pub(crate) struct Transaction {
    pub(crate) connection: Py<Connection>,
    scope: Arc<AtomicBool>,
    owns: AtomicBool,
    entered: AtomicBool,
    finished: AtomicBool,
    active: AtomicBool,
    cursor: Mutex<Option<CursorHandle>>,
    format: crate::cursor::CursorFormat,
    streaming: bool,
    prepared: bool,
}
struct Operation<'a>(&'a AtomicBool);
impl Drop for Operation<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
pub(crate) const ROLLBACK_CONFIRMED: &str = "ROLLBACK of the current transaction was confirmed; earlier commits and nontransactional effects are not undone.";
pub(crate) const DRAIN_FAILED: &str =
    "COMMIT was not attempted because draining the active response failed.";
pub(crate) const ROLLBACK_UNAVAILABLE: &str = "ROLLBACK was not attempted because the connection is retired; closing does not confirm a rollback.";
pub(crate) const COMMIT_CONFIRMED: &str = "COMMIT was fully confirmed; the later local failure does not make its outcome unknown. No rollback or repeated commit was sent.";

pub(crate) struct ScopeExit {
    pub(crate) result: PyResult<bool>,
    pub(crate) commit_confirmed: bool,
    pub(crate) interrupted: bool,
}

/// Record the rollback fact on the primary exception independently of the cleanup error.
pub(crate) fn note_rollback_failure(py: Python<'_>, primary: &PyErr, outcome: FailureOutcome) {
    let message = match outcome {
        FailureOutcome::NotSent => "ROLLBACK was not attempted. No rollback request was sent.",
        FailureOutcome::Sending | FailureOutcome::AwaitingResponse | FailureOutcome::Paused(_) => {
            "ROLLBACK outcome is unknown. Sending began without complete confirmation. No rollback was replayed."
        }
        FailureOutcome::ServerErr => {
            "The server returned an error for ROLLBACK. Rollback was not confirmed."
        }
        FailureOutcome::Confirmed => ROLLBACK_CONFIRMED,
    };
    errors::note(py, primary, message);
}

impl Transaction {
    pub(crate) fn new(
        connection: Py<Connection>,
        scope: Arc<AtomicBool>,
        format: crate::cursor::CursorFormat,
        streaming: bool,
        prepared: bool,
    ) -> Self {
        Self {
            connection,
            scope,
            owns: AtomicBool::new(false),
            entered: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            active: AtomicBool::new(false),
            cursor: Mutex::new(None),
            format,
            streaming,
            prepared,
        }
    }
    fn operation(&self, py: Python<'_>) -> PyResult<Operation<'_>> {
        if self
            .active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(errors::client(
                py,
                ClientErrorCode::InterfaceBusy,
                "Transaction context is busy entering or exiting another operation",
            ));
        }
        Ok(Operation(&self.active))
    }
    fn release(&self) {
        if self.owns.swap(false, Ordering::AcqRel) {
            self.scope.store(false, Ordering::Release);
        }
    }
    fn note(py: Python<'_>, primary: &PyErr, message: impl AsRef<str>) {
        errors::note(py, primary, message);
    }
    fn rollback_after_error(
        connection: &Connection,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        primary: &PyErr,
    ) -> PyResult<bool> {
        if connection.native.is_closed() {
            Self::note(py, primary, ROLLBACK_UNAVAILABLE);
            return Ok(false);
        }
        if budget.check().is_err() {
            Self::note(
                py,
                primary,
                "ROLLBACK was not attempted because the existing operation deadline has expired; the unsafe connection was retired without a new cleanup timeout.",
            );
            lease.invalidate();
            return Ok(false);
        }
        let mut attempt = ControlAttempt::default();
        let result = connection.control_operation(
            py,
            lease,
            b"ROLLBACK AND NO CHAIN NO RELEASE",
            budget,
            &mut attempt,
        );
        let Err(error) = result else {
            Self::note(py, primary, ROLLBACK_CONFIRMED);
            return Ok(false);
        };
        let interrupted = matches!(error, OpError::Signal(_));
        if interrupted && matches!(attempt.outcome, FailureOutcome::NotSent) {
            Self::note(
                py,
                primary,
                "ROLLBACK was not attempted because a signal interrupted cleanup before sending.",
            );
        } else if !attempt.outcome.unknown() || !primary.value(py).is(error.error().value(py)) {
            // For an unknown outcome, control_operation already annotated the
            // same exception if the signal handler re-raised the primary.
            note_rollback_failure(py, primary, attempt.outcome);
        }
        if !attempt.confirmed() {
            if interrupted {
                connection.cancel_checkout();
            }
            lease.invalidate();
        }
        errors::record_additional(py, primary, error.into(), "transaction.rollback", true)?;
        Ok(interrupted)
    }
}
impl Drop for Transaction {
    fn drop(&mut self) {
        self.release();
    }
}
#[pymethods]
impl Transaction {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "_Transaction objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    fn __traverse__(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.connection)?;
        let cursor = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match cursor.as_ref() {
            Some(handle) => handle.with_core(|_, object| visit.call(object)),
            None => Ok(()),
        }
    }

    fn __clear__(&self) {
        let cursor = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(cursor);
    }

    fn __enter__(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.begin_scope(py, false).map_err(PyErr::from)
    }
    /// Commit on success or roll back on error and preserve the primary exception.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __exit__(
        &self,
        py: Python<'_>,
        typ: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        traceback: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let _ = (typ, traceback);
        self.finish_scope(py, value, false)?.result
    }
}
impl Transaction {
    pub(crate) fn begin_scope(&self, py: Python<'_>, pooled: bool) -> Result<Py<PyAny>, OpError> {
        self.enter(py, pooled)
            .map_err(|error| error.at(py, "transaction.enter"))
    }
    fn enter(&self, py: Python<'_>, pooled: bool) -> Result<Py<PyAny>, OpError> {
        let _operation = self.operation(py)?;
        if self.entered.load(Ordering::Acquire) {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "This transaction context cannot be entered more than once",
            )
            .into());
        }
        let connection = self.connection.borrow(py);
        connection.open(py)?;
        py.check_signals().map_err(OpError::Signal)?;
        connection
            .native
            .observe_command()
            .map_err(|error| errors::access(py, error))?;
        let (options, timeouts) = {
            let runtime = connection.runtime(py)?;
            (runtime.options, runtime.timeouts)
        };
        let mut budget = timeouts.operation();
        let _preflight = self
            .format
            .preflight(py, options, connection.output_types())?;
        connection.open(py)?;
        OpError::check(py, &budget)?;
        self.entered.store(true, Ordering::Release);
        if self
            .scope
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Connection already owns a managed transaction scope; no BEGIN was sent",
            )
            .into());
        }
        self.owns.store(true, Ordering::Release);
        let result = (|| {
            let mut lease = connection.acquire(py, &mut budget)?;
            let mut status = connection.facts(py)?.status;
            if status.is_none() {
                // One necessary read obtains actual protocol status. A constant
                // SELECT does not access a transactional table or replace any
                // user's Cursor result, and shares the original entry budget.
                connection.control_operation(
                    py,
                    &mut lease,
                    b"SELECT 1",
                    &mut budget,
                    &mut ControlAttempt::default(),
                )?;
                status = connection.facts(py)?.status;
            }
            let status = status.ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "The actual transaction state is unknown; no BEGIN was sent",
                )
            })?;
            if status.contains(StatusFlags::SERVER_STATUS_IN_TRANS) {
                return Err(errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "Connection already has an active server transaction; no BEGIN was sent",
                )
                .into());
            }
            let mut begin = ControlAttempt::default();
            let entered: Result<_, OpError> = (|| {
                connection.control_operation(
                    py,
                    &mut lease,
                    b"START TRANSACTION",
                    &mut budget,
                    &mut begin,
                )?;
                if pooled {
                    OpError::check(py, &budget)?;
                    return Ok(self.connection.clone_ref(py).into_any());
                }
                let cursor = CursorCore::create(
                    py,
                    self.connection.clone_ref(py),
                    connection.output_types().clone_ref(py),
                    options,
                    self.format,
                    self.streaming,
                    self.prepared,
                )?;
                OpError::check(py, &budget)?;
                *self.cursor.lock().map_err(|poison| {
                    drop(poison);
                    connection.native.retire();
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "transaction cursor ownership is unavailable",
                    )
                })? = Some(cursor.clone_ref(py));
                Ok(cursor.object(py))
            })();
            if let Err(error) = &entered {
                let error = error.error();
                if begin.confirmed() {
                    Self::rollback_after_error(&connection, py, &mut lease, &mut budget, error)?;
                } else if begin.started() && connection.native.is_closed() {
                    Self::note(
                        py,
                        error,
                        "BEGIN entered sending but no complete confirmation was received; transaction start is unknown, and the connection was retired.",
                    );
                }
            }
            entered
        })();
        if result.is_err() {
            self.release();
        }
        result
    }
    pub(crate) fn finish_scope(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        pooled: bool,
    ) -> PyResult<ScopeExit> {
        let _operation = self.operation(py)?;
        if !self.owns.load(Ordering::Acquire) || self.finished.swap(true, Ordering::AcqRel) {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "This transaction context has no active entry to exit",
            ));
        }
        let connection = self.connection.borrow(py);
        let cursor = self
            .cursor
            .lock()
            .map_err(|poison| {
                drop(poison);
                connection.native.retire();
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "transaction cursor ownership is unavailable",
                )
            })?
            .take();
        let business = (!value.is_none()).then(|| PyErr::from_value(value.clone()));
        let mut primary = business.as_ref().map(|error| error.clone_ref(py));
        let mut commit_confirmed = false;
        let mut interrupted = false;
        let mut acquired = false;
        let action = if business.is_some() {
            "ROLLBACK"
        } else {
            "COMMIT"
        };
        let mut unattempted = None;
        let mut cleanup_error = None;
        let mut exit_budget = None;
        // Complete mandatory connection and cursor cleanup before propagating
        // a fresh interrupt or allocation failure from diagnostic capture.
        let mut capture_failure = None;
        let mut capture = |result: PyResult<()>| {
            if let Err(error) = result {
                capture_failure.get_or_insert(error);
            }
        };
        let finish = (|| {
            let budget = exit_budget.insert(connection.runtime(py)?.timeouts.operation());
            if let Some(cursor) = &cursor
                && let Err(error) = cursor.finish_response(py, budget)
            {
                if let Some(existing) = &primary {
                    capture(errors::record_additional(
                        py,
                        existing,
                        error,
                        "transaction.drain",
                        true,
                    ));
                } else {
                    primary = Some(errors::at(py, error, "transaction.drain"));
                }
            }
            let mut lease = connection.acquire(py, budget)?;
            acquired = true;
            if let Some(primary) = &primary {
                if business.is_none() {
                    Self::note(py, primary, DRAIN_FAILED);
                }
                match Self::rollback_after_error(&connection, py, &mut lease, budget, primary) {
                    Ok(signal) => interrupted |= signal,
                    Err(error) => capture(Err(error)),
                }
            } else {
                let mut commit = ControlAttempt::default();
                let result = connection.control_operation(
                    py,
                    &mut lease,
                    b"COMMIT AND NO CHAIN NO RELEASE",
                    budget,
                    &mut commit,
                );
                commit_confirmed = commit.confirmed();
                if let Err(error) = result {
                    interrupted = matches!(error, OpError::Signal(_));
                    let error = errors::at(py, error.into(), "transaction.commit");
                    if commit.confirmed() {
                        Self::note(py, &error, COMMIT_CONFIRMED);
                    } else if commit.started() && connection.native.is_closed() {
                        Self::note(
                            py,
                            &error,
                            "COMMIT entered sending without complete confirmation; commit outcome is unknown. No replay or rollback was sent on the retired connection.",
                        );
                    } else {
                        if !commit.started() {
                            Self::note(py, &error, "COMMIT was not attempted.");
                            if connection.native.is_closed() {
                                Self::note(
                                    py,
                                    &error,
                                    "COMMIT was not sent because the connection was retired; no replay or rollback was sent.",
                                );
                            }
                        }
                        match Self::rollback_after_error(
                            &connection,
                            py,
                            &mut lease,
                            budget,
                            &error,
                        ) {
                            Ok(signal) => interrupted |= signal,
                            Err(error) => capture(Err(error)),
                        }
                    }
                    return Err(error);
                }
            }
            Ok(())
        })();
        if let Err(error) = finish {
            if !acquired {
                if pooled {
                    connection.force_discard();
                }
                unattempted = Some(error.clone_ref(py));
            }
            if let Some(existing) = &primary {
                capture(errors::record_additional(
                    py,
                    existing,
                    error,
                    "transaction.exit",
                    acquired,
                ));
            } else {
                primary = Some(errors::at(py, error, "transaction.exit"));
            }
        }
        if let Some(cursor) = cursor
            && let Err(error) = cursor.close_for_transaction(py, exit_budget.as_mut())
        {
            // This mandatory cleanup differs from an ordinary busy close:
            // the completed context must not leave its Cursor reusable.
            cursor.retire(py);
            if unattempted.is_some() {
                cleanup_error = Some(error.clone_ref(py));
            }
            if let Some(existing) = &primary {
                capture(errors::record_additional(
                    py,
                    existing,
                    error,
                    "cursor.close",
                    unattempted.is_none(),
                ));
            } else {
                if commit_confirmed {
                    Self::note(
                        py,
                        &error,
                        "COMMIT was fully confirmed; subsequent Cursor cleanup failed. No rollback or repeated commit was sent.",
                    );
                }
                primary = Some(error);
            }
        }
        self.release();
        if let (Some(reason), Some(error)) = (unattempted, primary.as_ref()) {
            let lifecycle = if connection.native.is_closed() {
                "The connection is locally retired."
            } else {
                "This exit did not close the connection or cancel the in-flight command."
            };
            let cleanup_detail = cleanup_error
                .and_then(|error| {
                    let summary = errors::intrinsic_error_summary(py, &error).ok()?;
                    errors::message(py, format_args!(" Cleanup also failed: {summary}.")).ok()
                })
                .unwrap_or_default();
            let reason = errors::intrinsic_error_summary(py, &reason).ok();
            let reason = reason.as_deref().unwrap_or("details unavailable");
            errors::note_format(
                py,
                error,
                format_args!(
                    "SQLAero context:\nTransaction: {action} was not attempted: {reason}. No transaction-control command was sent by this exit; no new confirmation of server transaction state was obtained.\nCleanup: This scope's Cursor was closed or retired and its local scope was released.{cleanup_detail}\nConnection: {lifecycle}"
                ),
            );
        }
        if let Some(error) = capture_failure {
            return Err(error);
        }
        let result = match primary {
            Some(error) if business.is_none() => Err(error),
            _ => Ok(false),
        };
        Ok(ScopeExit {
            result,
            commit_confirmed,
            interrupted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::tests::connected_pair;
    use pyo3::types::PyDict;
    use std::io::Read;

    #[test]
    fn transaction_preflight_stages() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let (owner, mut peer) = connected_pair(py);
            let globals = PyDict::new(py);
            let module = PyModule::new(py, "transaction_native")?;
            crate::_sqlaero(&module)?;
            globals.set_item("m", module)?;
            globals.set_item("conn", owner.bind(py))?;
            py.run(
                cr#"
import sys, time
from importlib.util import spec_from_loader

tx = conn.transaction(m.ArrowCursor)
stages = []
def reject(context, expected, code=None):
    try:
        context.__enter__()
    except expected as error:
        assert type(error) is expected
        if code is not None:
            assert error.code == code
            stages.append(error.error_info.stage)
        return error
    raise AssertionError("unexpected transaction entry")

class ArrowLoader:
    calls = 0
    def find_spec(self, fullname, path, target=None):
        if fullname == "pyarrow":
            return spec_from_loader(fullname, self)
    def create_module(self, spec):
        return None
    def exec_module(self, module):
        self.calls += 1
        if failure is not None:
            raise failure
        module.__version__ = version
        module.Table = type("Table", (), {})
        module.RecordBatchReader = type("Reader", (), {"from_stream": staticmethod(int)})
        if delay_import:
            time.sleep(0.05)

loader = ArrowLoader()
saved = sys.modules.pop("pyarrow", None)
sys.meta_path.insert(0, loader)
try:
    conn.decode_json = True
    reject(tx, m.NotSupportedError, 65556)
    assert loader.calls == 0
    conn.decode_json = False
    failure = ModuleNotFoundError(name="pyarrow")
    assert reject(tx, ModuleNotFoundError).name == "pyarrow"
    assert loader.calls == 1
    for failure in (ModuleNotFoundError(name="dependency"), KeyboardInterrupt()):
        assert reject(tx, type(failure)) is failure
    assert loader.calls == 3
    failure = None
    delay_import = False
    version = "17.0.0"
    reject(tx, m.NotSupportedError, 65556)
    assert loader.calls == 4
    sys.modules.pop("pyarrow")
    delay_import = True
    version = "18.0.0"
    conn.operation_timeout = 0.02
    reject(tx, m.OperationalTimeoutError, 65544)
    assert loader.calls == 5 and not conn.closed
finally:
    sys.meta_path.remove(loader)
    sys.modules.pop("pyarrow", None)
    if saved is not None:
        sys.modules["pyarrow"] = saved
"#,
                Some(&globals),
                None,
            )?;
            let tx = globals
                .get_item("tx")?
                .unwrap()
                .cast_into::<Transaction>()?;
            let state = tx.borrow();
            assert!(!state.entered.load(Ordering::Acquire));
            assert!(!state.owns.load(Ordering::Acquire));
            assert!(!state.scope.swap(true, Ordering::AcqRel));
            py.run(
                cr#"
conn.operation_timeout = 2
other = conn.transaction()
for reason in ("already owns", "more than once"):
    error = reject(other, m.InterfaceError)
    assert reason in str(error) and error.error_info.stage == "transaction.enter", repr(error)
"#,
                Some(&globals),
                None,
            )?;
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            let stages: Vec<Option<String>> = globals.get_item("stages")?.unwrap().extract()?;
            assert_eq!(stages, vec![Some("transaction.enter".to_owned()); 3]);
            Ok(())
        })
    }
}
