//! Prepared control ownership over the existing native channel and deadline.
//!
//! PREPARE is never target-SQL execution. CLOSE has no server acknowledgement.
//! Dropping a synchronized handle records only its native ID for a later safe
//! command boundary; dropping an unread response still retires its connection.

use crate::{connection::Connection, errors};
use pyo3::prelude::*;
use sqlaero_core::{
    error::ClientErrorCode,
    protocol::prepared::{Close, Prepare, Statement},
    session::{
        query::RequestProgress,
        shared::{AccessError, CommandLease, Connection as NativeConnection},
        state::Facts,
    },
    transport::{channel::ControlStep, deadline::IoBudget},
};
use std::sync::Arc;

/// Server preparation preserves these actual session semantics. Transaction
/// boundaries, result encoding, UTC value policy and limits are not a substitute
/// for schema/SQL-mode/collation confirmation and do not define SQL identity.
#[derive(PartialEq, Eq)]
pub(crate) struct Context {
    database: Option<Vec<u8>>,
    sql_mode: String,
    client_charset: String,
    connection_charset: String,
    collation: String,
}

#[derive(Debug)]
enum ContextError {
    Missing,
    Allocation,
}

impl ContextError {
    fn into_python(self, py: Python<'_>) -> PyErr {
        match self {
            Self::Missing => errors::client(
                py,
                ClientErrorCode::SessionState,
                "The current prepared statement's schema or lexical context is unconfirmed; no earlier context was substituted",
            ),
            Self::Allocation => errors::memory_error(py),
        }
    }
}

impl Context {
    fn matches(&self, facts: &Facts) -> bool {
        facts.database.as_ref().map(|value| value.as_deref()) == Some(self.database.as_deref())
            && facts.sql_mode.as_deref() == Some(self.sql_mode.as_str())
            && facts.client_charset.as_deref() == Some(self.client_charset.as_str())
            && facts.connection_charset.as_deref() == Some(self.connection_charset.as_str())
            && facts.connection_collation.as_deref() == Some(self.collation.as_str())
    }

    // The facts guard is held here. Even allocation failures must stay native
    // until it is released, so py_util::copy_str cannot be used in this scope.
    fn try_from_facts(facts: &Facts) -> Result<Self, ContextError> {
        fn copy(value: &Option<String>) -> Result<String, ContextError> {
            let value = value.as_deref().ok_or(ContextError::Missing)?;
            let mut owned = String::new();
            owned
                .try_reserve_exact(value.len())
                .map_err(|_| ContextError::Allocation)?;
            owned.push_str(value);
            Ok(owned)
        }

        let database = match facts.database.as_ref().ok_or(ContextError::Missing)? {
            Some(bytes) => {
                let mut owned = Vec::new();
                owned
                    .try_reserve_exact(bytes.len())
                    .map_err(|_| ContextError::Allocation)?;
                owned.extend_from_slice(bytes);
                Some(owned)
            }
            None => None,
        };
        Ok(Self {
            database,
            sql_mode: copy(&facts.sql_mode)?,
            client_charset: copy(&facts.client_charset)?,
            connection_charset: copy(&facts.connection_charset)?,
            collation: copy(&facts.connection_collation)?,
        })
    }
}

pub(crate) struct Handle {
    pub(crate) info: Statement,
    connection: Arc<NativeConnection>,
    armed: bool,
}

pub(crate) struct Cached {
    template: crate::target::mysql::binding::PreparedTemplate,
    context: Context,
    handle: Handle,
}

/// These actual server errors explicitly reject the current prepared handle
/// or its reprepare. Ordinary SQL errors do not erase a synchronized handle.
pub(crate) fn invalidates(error: &sqlaero_core::session::query::QueryError) -> bool {
    matches!(error, sqlaero_core::session::query::QueryError::Result(
        sqlaero_core::result::text::ResultError::Server(server))
        if matches!(server.error_code(), 1243 | 1615))
}

/// Resolve one Cursor's single current slot after complete local row encoding.
/// Replacement releases the old handle before preparing the new SQL. No retry
/// or text fallback occurs, including for unknown/invalidated server handles.
pub(crate) fn resolve(
    py: Python<'_>,
    connection: &Connection,
    lease: &mut CommandLease<'_>,
    template: crate::target::mysql::binding::PreparedTemplate,
    budget: &mut IoBudget,
    slot: &mut Option<Cached>,
) -> PyResult<u32> {
    let mut facts = connection.facts(py)?;
    if facts.needs_context() || facts.database.is_none() {
        drop(facts);
        connection.confirm_session_state(py, lease, budget)?;
        facts = connection.facts(py)?;
    }
    if let Some(cached) = slot.as_ref()
        && cached.template.key == template.key
        && cached.template.parameters == template.parameters
        && (Arc::ptr_eq(&cached.template.request, &template.request)
            || cached.template.request.as_slice() == template.request.as_slice())
        && cached.context.matches(&facts)
    {
        return Ok(cached.handle.info.id);
    }
    let context = Context::try_from_facts(&facts);
    drop(facts);
    let context = context.map_err(|error| error.into_python(py))?;
    // Complete fallible local request ownership before retiring the old slot.
    let mut request = Vec::new();
    request
        .try_reserve_exact(template.request.len())
        .map_err(|error| {
            errors::wire(
                py,
                sqlaero_core::protocol::framing::WireError::Allocation(error),
            )
        })?;
    request.extend_from_slice(&template.request);
    if let Some(old) = slot.take() {
        old.handle.close(py, connection, lease, budget)?;
    }
    let handle = prepare(py, connection, lease, request, budget)?;
    if handle.info.parameters != template.parameters {
        let error = errors::client_format(
            py,
            ClientErrorCode::ParameterCount,
            format_args!(
                "MySQL prepared {} parameter positions, but the safely bound template supplies {}; the target SQL was not executed",
                handle.info.parameters, template.parameters
            ),
        );
        if let Err(cleanup) = handle.close(py, connection, lease, budget) {
            errors::additional(py, &error, cleanup, "cursor.statement_close");
        }
        return Err(error);
    }
    let id = handle.info.id;
    *slot = Some(Cached {
        template,
        context,
        handle,
    });
    Ok(id)
}

impl Handle {
    pub(crate) fn close(
        mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
    ) -> PyResult<()> {
        if !Arc::ptr_eq(&self.connection, &connection.native) {
            return Err(errors::client(
                py,
                ClientErrorCode::InternalState,
                "A prepared statement cannot be released on a different physical Connection",
            ));
        }
        let result = release_id(py, connection, lease, self.info.id, budget);
        // release_id retires on failure. No ID remains live in a reusable
        // connection, and Drop must not schedule a duplicate CLOSE.
        self.armed = false;
        result.map_err(PyErr::from)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.armed {
            let _recorded_or_retired = self.connection.defer_statement(self.info.id);
        }
    }
}

pub(crate) fn prepare(
    py: Python<'_>,
    connection: &Connection,
    lease: &mut CommandLease<'_>,
    request: Vec<u8>,
    budget: &mut IoBudget,
) -> PyResult<Handle> {
    let result = (|| {
        crate::control::check(py, budget)?;
        let limit = connection.result_limit;
        let session = lease.info().map_err(|error| errors::access(py, error))?;
        let mut job = Prepare::new(
            request,
            session.capabilities,
            session.max_send,
            session.max_receive,
            limit,
            Arc::clone(&connection.native.result_pool),
        )
        .map_err(|error| errors::query(py, error))?;
        loop {
            let mut io = lease
                .prepare_io()
                .map_err(|error| errors::access(py, error))?;
            let step = py.detach(|| io.advance(&mut job, budget));
            let error = match step {
                Ok(ControlStep::Ready(info)) => {
                    let handle = Handle {
                        info,
                        connection: Arc::clone(&connection.native),
                        armed: true,
                    };
                    // The native handle exists before a fallible host checkpoint.
                    // If it fails, Drop records safe deferred release, not replay.
                    crate::control::check(py, budget)?;
                    return Ok(handle);
                }
                Ok(ControlStep::Control) => match crate::control::check(py, budget) {
                    Ok(()) => continue,
                    Err(error) => error,
                },
                Err(error) => errors::query(py, error),
            };
            if job.received_server_err() {
                if let Some(id) = job.statement_id() {
                    let _recorded_or_retired = connection.native.defer_statement(id);
                }
            } else if job.progress() != RequestProgress::NotSent {
                // Prepare reports a discarded compressed first frame as NotSent.
                lease.invalidate();
            }
            return Err(error);
        }
    })();
    result.map_err(|error| {
        errors::note(py,&error,
            "The target SQL was not executed: PREPARE or its local handoff failed before EXECUTE. No EXECUTE or replay was sent. Any newly allocated handle is safely scheduled for release or released with its retired physical session.");
        errors::at(py,error,"cursor.prepare")
    })
}

pub(crate) struct FlushFailure {
    error: PyErr,
    unavailable: bool,
}

impl From<FlushFailure> for PyErr {
    fn from(failure: FlushFailure) -> Self {
        failure.error
    }
}

impl FlushFailure {
    pub(crate) fn is_unavailable(&self, py: Python<'_>) -> bool {
        self.unavailable
            && !self
                .error
                .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
    }

    fn access(py: Python<'_>, error: AccessError) -> Self {
        Self {
            unavailable: error == AccessError::Closed,
            error: errors::access(py, error),
        }
    }

    fn checkpoint(py: Python<'_>, budget: &IoBudget) -> Result<(), Self> {
        py.check_signals().map_err(Self::from)?;
        budget.check().map_err(|error| Self {
            error: errors::timeout(py, error),
            unavailable: true,
        })
    }
}

impl From<PyErr> for FlushFailure {
    fn from(error: PyErr) -> Self {
        Self {
            error,
            unavailable: false,
        }
    }
}

pub(crate) fn flush(
    py: Python<'_>,
    connection: &Connection,
    lease: &mut CommandLease<'_>,
    budget: &mut IoBudget,
) -> Result<(), FlushFailure> {
    while let Some(id) = connection
        .native
        .take_deferred_statement(lease)
        .map_err(|error| FlushFailure::access(py, error))?
    {
        release_id(py, connection, lease, id, budget)?;
    }
    if connection.native.is_closed() {
        return Err(FlushFailure::access(py, AccessError::Closed));
    }
    Ok(())
}

fn release_id(
    py: Python<'_>,
    connection: &Connection,
    lease: &mut CommandLease<'_>,
    id: u32,
    budget: &mut IoBudget,
) -> Result<(), FlushFailure> {
    let mut discarded_unsent = false;
    let result: Result<(), FlushFailure> = (|| {
        FlushFailure::checkpoint(py, budget)?;
        let session = lease
            .info()
            .map_err(|error| FlushFailure::access(py, error))?;
        let mut job =
            Close::new_control(id, session.max_send).map_err(|error| errors::wire(py, error))?;
        loop {
            let mut io = lease
                .statement_close_io()
                .map_err(|error| FlushFailure::access(py, error))?;
            match py.detach(|| io.advance(&mut job, budget)) {
                Ok(ControlStep::Ready(())) => return Ok(()),
                Ok(ControlStep::Control) => FlushFailure::checkpoint(py, budget)?,
                Err(error) => {
                    discarded_unsent = job.discarded_unsent_command();
                    return Err(FlushFailure {
                        unavailable: crate::connection::unavailable(&error),
                        error: errors::query(py, error),
                    });
                }
            }
        }
    })();
    result.map_err(|failure| {
        failed_release(py, &connection.native, lease, id, discarded_unsent, failure)
    })?;
    if connection.native.is_closed() {
        return Err(FlushFailure {
            error: errors::client(
                py,
                ClientErrorCode::SessionState,
                "The physical Connection was retired while releasing a prepared statement",
            ),
            unavailable: true,
        });
    }
    Ok(())
}

fn failed_release(
    py: Python<'_>,
    connection: &NativeConnection,
    lease: &mut CommandLease<'_>,
    id: u32,
    discarded_unsent: bool,
    failure: FlushFailure,
) -> FlushFailure {
    // Only the core's explicit discard result certifies restoration to a
    // clean command boundary. Keep the existing retirement policy for
    // checkpoint and CLOSE construction errors outside that result.
    if discarded_unsent && connection.requeue_deferred_statement(lease, id) {
        errors::note(
            py,
            &failure.error,
            "The deferred statement CLOSE failed locally before any wire bytes were written. Its statement ID was returned to the deferred release queue. This failure did not retire the physical Connection; the target SQL was not sent.",
        );
        return FlushFailure {
            error: errors::at(py, failure.error, "cursor.statement_close"),
            unavailable: false,
        };
    }
    lease.invalidate();
    errors::note(
        py,
        &failure.error,
        "Releasing a prepared statement could not complete safely within the existing operation. The physical Connection was retired; the target SQL was not replayed. CLOSE has no server acknowledgement and is not a transaction commit.",
    );
    FlushFailure {
        error: errors::at(py, failure.error, "cursor.statement_close"),
        unavailable: failure.unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::tests::connected_pair;
    use sqlaero_core::transport::deadline::TimeoutKind;
    use std::io::Read;

    #[test]
    fn prepared_identity_distinguishes_missing_schema_and_changed_context() {
        Python::initialize();
        Python::attach(|py| {
            let (connection, _peer) = connected_pair(py);
            let connection = connection.borrow(py);
            let mut facts = connection.facts(py).unwrap();
            let no_schema = Context::try_from_facts(&facts).unwrap();
            assert!(no_schema.matches(&facts));
            facts.database = Some(Some(b"schema".to_vec()));
            assert!(!no_schema.matches(&facts));
            let context = Context::try_from_facts(&facts).unwrap();
            assert!(context.matches(&facts));
            facts.sql_mode = Some("ANSI_QUOTES".into());
            assert!(!context.matches(&facts));
            facts.database = None;
            assert!(!no_schema.matches(&facts));
            let missing = Context::try_from_facts(&facts);
            drop(facts);
            let missing = missing.err().unwrap().into_python(py);
            assert_eq!(
                missing
                    .value(py)
                    .getattr("code")
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                ClientErrorCode::SessionState as u32
            );
        });
    }

    #[test]
    fn close_failure_only_requeues_core_certified_discard() {
        Python::initialize();
        Python::attach(|py| {
            for discarded_unsent in [false, true] {
                let (connection, mut peer) = connected_pair(py);
                let connection = connection.borrow(py);
                let id = 17;
                assert!(connection.native.defer_statement(id));
                let mut lease = connection.native.try_command().unwrap();
                assert_eq!(
                    connection.native.take_deferred_statement(&lease),
                    Ok(Some(id))
                );
                let error = errors::builtin_message::<pyo3::exceptions::PyOSError>(py, "original");
                let failure = failed_release(
                    py,
                    &connection.native,
                    &mut lease,
                    id,
                    discarded_unsent,
                    FlushFailure {
                        error: error.clone_ref(py),
                        unavailable: true,
                    },
                );
                assert!(failure.error.value(py).is(error.value(py)));
                let notes: Vec<String> = failure
                    .error
                    .value(py)
                    .getattr("__notes__")
                    .unwrap()
                    .extract()
                    .unwrap();
                drop(lease);
                if discarded_unsent {
                    assert!(!failure.is_unavailable(py));
                    assert!(notes[0].contains("returned to the deferred release queue"));
                    assert!(notes[0].contains("target SQL was not sent"));
                    let mut lease = connection.native.try_command().unwrap();
                    let timeout = Some(std::time::Duration::from_secs(2));
                    let mut budget =
                        IoBudget::new(TimeoutKind::Operation, timeout, timeout, timeout);
                    assert!(flush(py, &connection, &mut lease, &mut budget).is_ok());
                    assert_eq!(connection.native.take_deferred_statement(&lease), Ok(None));
                    let mut close = [0; 9];
                    peer.read_exact(&mut close).unwrap();
                    assert_eq!(close, [5, 0, 0, 0, 0x19, 17, 0, 0, 0]);
                } else {
                    assert!(failure.is_unavailable(py));
                    assert!(notes[0].contains("physical Connection was retired"));
                    assert!(matches!(
                        connection.native.try_command(),
                        Err(AccessError::Closed)
                    ));
                    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
                }
            }
        });
    }
}
