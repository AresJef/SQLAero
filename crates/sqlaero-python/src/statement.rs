//! Prepared control ownership over the existing native channel and deadline.
//!
//! PREPARE is never target-SQL execution. CLOSE has no server acknowledgement.
//! The physical cache records evictions and one-shot IDs for a safe command
//! boundary. Dropping an unread response still retires its connection.

use crate::{
    connection::{Connection, OpError},
    errors,
};
use pyo3::prelude::*;
use sqlaero_core::{
    error::ClientErrorCode,
    protocol::prepared::{Close, Prepare, Statement},
    session::{
        cache::Key,
        query::RequestProgress,
        shared::{AccessError, CommandLease, Connection as NativeConnection},
    },
    transport::{channel::ControlStep, deadline::IoBudget},
};
use std::sync::Arc;

/// Resolve only after local validation. Failed preparation leaves the LRU untouched.
pub(crate) fn resolve(
    py: Python<'_>,
    connection: &Connection,
    lease: &mut CommandLease<'_>,
    template: crate::target::mysql::binding::PreparedTemplate,
    budget: &mut IoBudget,
    source: Option<&[u8]>,
) -> PyResult<u32> {
    flush(py, connection, lease, budget)?;
    let mut facts = connection.facts(py)?;
    if facts.needs_context() || facts.database.is_none() {
        drop(facts);
        connection.confirm_session_state(py, lease, budget)?;
        facts = connection.facts(py)?;
    }
    if facts.needs_context() || facts.database.is_none() {
        drop(facts);
        return Err(errors::client(
            py,
            ClientErrorCode::SessionState,
            "The prepared statement schema or lexical context is unconfirmed",
        ));
    }
    drop(facts);
    let context = connection.context(py)?.0;
    debug_assert_eq!(template.key.charset, context.codec.name());
    let sql = source.unwrap_or_else(|| &template.request[1..]);
    let capacity = connection.statement_cache_size;
    if capacity > 0 {
        let cache = lease.cache().map_err(|e| errors::access(py, e))?;
        let facts = connection.facts(py)?;
        if let Some(key) = Key::new(sql, &context, &facts, capacity)
            && let Some(id) = cache.resolve(&key, &template.request, template.parameters)
        {
            return Ok(id);
        }
    }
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
    let handle = prepare(py, connection, lease, request, budget)?;
    if handle.parameters != template.parameters {
        let error = parameter_count(py, handle, template.parameters);
        return Err(error);
    }
    if capacity > 0 {
        let cache = lease.cache().map_err(|e| errors::access(py, e))?;
        let facts = connection.facts(py)?;
        if let Some(key) = Key::new(sql, &context, &facts, capacity) {
            cache.install(key, capacity, handle, Arc::clone(&template.request));
        }
    }
    Ok(handle.id)
}

pub(crate) fn prepare(
    py: Python<'_>,
    connection: &Connection,
    lease: &mut CommandLease<'_>,
    request: Vec<u8>,
    budget: &mut IoBudget,
) -> PyResult<Statement> {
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
                    // The driver registered a one-shot release before this checkpoint.
                    crate::control::check(py, budget)?;
                    return Ok(info);
                }
                Ok(ControlStep::Control) => match OpError::check(py, budget) {
                    Ok(()) => continue,
                    Err(error) => error,
                },
                Err(error) => {
                    let mapped = prepare_error(
                        py,
                        error,
                        lease.cache().ok().map(|cache| cache.handles()),
                        connection.statement_cache_size,
                    );
                    OpError::Failure(mapped)
                }
            };
            if job.received_server_err() {
                if let Some(id) = job.statement_id() {
                    let _recorded_or_retired = connection.native.defer_statement(id);
                }
            } else if job.progress() != RequestProgress::NotSent {
                // Prepare reports a discarded compressed first frame as NotSent.
                if matches!(error, OpError::Signal(_)) {
                    connection.cancel_checkout();
                }
                lease.invalidate();
            }
            return Err(error.into());
        }
    })();
    result.map_err(|error| prepare_failure(py, error))
}

pub(crate) fn parameter_count(py: Python<'_>, handle: Statement, expected: u16) -> PyErr {
    errors::client_format(
        py,
        ClientErrorCode::ParameterCount,
        format_args!(
            "MySQL prepared {} parameter positions, but the safely bound template supplies {}; the target SQL was not executed",
            handle.parameters, expected
        ),
    )
}
pub(crate) fn prepare_error(
    py: Python<'_>,
    error: sqlaero_core::session::query::QueryError,
    handles: Option<usize>,
    capacity: u16,
) -> PyErr {
    let quota = matches!(
        &error,
        sqlaero_core::session::query::QueryError::Result(
            sqlaero_core::result::text::ResultError::Server(server)
        ) if server.error_code()==1461
    );
    let mapped = errors::query(py, error);
    if quota && let Some(handles) = handles {
        errors::note_format(
            py,
            &mapped,
            format_args!(
                "This connection has {} cached prepared statements (statement_cache_size={}). max_prepared_stmt_count is shared across the entire server. Reduce statement_cache_size or Pool.max_size.",
                handles, capacity
            ),
        );
    }

    mapped
}
pub(crate) fn prepare_failure(py: Python<'_>, error: PyErr) -> PyErr {
    errors::note(
        py,
        &error,
        "The target SQL was not executed: PREPARE or its local handoff failed before EXECUTE. No EXECUTE or replay was sent. Any newly allocated handle is safely scheduled for release or released with its retired physical session.",
    );
    errors::at(py, error, "cursor.prepare")
}

pub(crate) struct FlushFailure {
    cause: OpError,
    unavailable: bool,
}

impl From<FlushFailure> for PyErr {
    fn from(failure: FlushFailure) -> Self {
        failure.cause.into()
    }
}

impl From<FlushFailure> for OpError {
    fn from(failure: FlushFailure) -> Self {
        failure.cause
    }
}

impl FlushFailure {
    pub(crate) fn is_unavailable(&self, py: Python<'_>) -> bool {
        self.unavailable
            && !self
                .cause
                .error()
                .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
    }

    fn access(py: Python<'_>, error: AccessError) -> Self {
        Self {
            unavailable: error == AccessError::Closed,
            cause: errors::access(py, error).into(),
        }
    }

    fn checkpoint(py: Python<'_>, budget: &IoBudget) -> Result<(), Self> {
        OpError::check(py, budget).map_err(|error| Self {
            unavailable: matches!(error, OpError::Failure(_)),
            cause: error,
        })
    }
}

impl From<PyErr> for FlushFailure {
    fn from(error: PyErr) -> Self {
        Self {
            cause: error.into(),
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
    while let Some(id) = lease
        .cache()
        .map_err(|e| FlushFailure::access(py, e))?
        .release()
    {
        release_id(py, connection, lease, id, budget)?;
    }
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
                        cause: errors::query(py, error).into(),
                    });
                }
            }
        }
    })();
    result.map_err(|failure| {
        if matches!(failure.cause, OpError::Signal(_)) {
            connection.cancel_checkout();
        }
        failed_release(py, &connection.native, lease, id, discarded_unsent, failure)
    })?;
    if connection.native.is_closed() {
        return Err(FlushFailure {
            cause: errors::client(
                py,
                ClientErrorCode::SessionState,
                "The physical Connection was retired while releasing a prepared statement",
            )
            .into(),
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
            failure.cause.error(),
            "The deferred statement CLOSE failed locally before any wire bytes were written. Its statement ID was returned to the deferred release queue. This failure did not retire the physical Connection; the target SQL was not sent.",
        );
        return FlushFailure {
            cause: failure.cause.at(py, "cursor.statement_close"),
            unavailable: false,
        };
    }
    lease.invalidate();
    errors::note(
        py,
        failure.cause.error(),
        "Releasing a prepared statement could not complete safely within the existing operation. The physical Connection was retired; the target SQL was not replayed. CLOSE has no server acknowledgement and is not a transaction commit.",
    );
    FlushFailure {
        cause: failure.cause.at(py, "cursor.statement_close"),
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
                        cause: error.clone_ref(py).into(),
                        unavailable: true,
                    },
                );
                assert!(failure.cause.error().value(py).is(error.value(py)));
                let notes: Vec<String> = failure
                    .cause
                    .error()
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
