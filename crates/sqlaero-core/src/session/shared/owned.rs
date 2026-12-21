//! Revocable command ownership. No socket reference survives a pending poll.
use super::*;
use crate::session::query::RequestProgress;
use crate::transport::asynchronous::{AsyncBlockingGate, CancelGate};
use crate::transport::channel::Pending;
use std::task::Poll;

/// Unique settlement callback. True means the wire was restored to its owner.
pub type OperationSettlement = Box<dyn FnOnce(bool) + Send>;

#[derive(Default)]
struct FirstWriteCommit {
    dirty: Option<bool>,
    stream: Option<Arc<()>>,
    deferred: Option<(usize, u32)>,
}

struct Operation {
    wire: WireSession,
    sent: bool,
    delivered: bool,
    commit: FirstWriteCommit,
    ticket: Option<OperationSettlement>,
}

/// Shared cancellation handle. The slot contains the only movable wire.
pub struct SharedOperationSlot {
    connection: Arc<Connection>,
    gate: CancelGate,
    state: Mutex<Option<Operation>>,
}

/// Exclusive, transferable authority for one operation.
pub struct OwnedLease {
    slot: Arc<SharedOperationSlot>,
    owner: Option<Arc<OwnedCommand>>,
}

impl Connection {
    /// Detach an idle async socket, preserving even a suspended result.
    /// # Errors
    /// Rejects concurrent work and retires a failed descriptor.
    pub fn detach_to_std(&self) -> Result<(), CloseError> {
        self.change_registration(Channel::detach_to_std)
    }

    /// Register an idle socket on the current reactor without redialing.
    /// # Errors
    /// A failed registration retires this connection alone.
    pub fn reattach_tokio(&self) -> Result<(), CloseError> {
        self.change_registration(Channel::reattach_tokio)
    }

    fn change_registration(
        &self,
        change: fn(&mut Channel) -> Result<(), ChannelError>,
    ) -> Result<(), CloseError> {
        let mut lease = self.try_close_command()?;
        let channel = &mut lease.live()?.channel;
        if !channel.transport.is_async() {
            return Err(WireError::Malformed("expected asynchronous channel").into());
        }
        if let Err(error) = change(channel) {
            lease.invalidate();
            return Err(error.into());
        }
        Ok(())
    }

    /// Acquire the same lifecycle permit used by synchronous commands.
    /// # Errors
    /// Returns Busy immediately on conflict or Closed after retirement.
    pub fn try_owned(
        self: &Arc<Self>,
        ticket: Option<OperationSettlement>,
    ) -> Result<OwnedLease, AccessError> {
        self.acquire_owned(None, ticket)
    }

    fn acquire_owned(
        self: &Arc<Self>,
        owner: Option<Arc<OwnedCommand>>,
        ticket: Option<OperationSettlement>,
    ) -> Result<OwnedLease, AccessError> {
        let mut lease = self.try_lease(owner.as_ref().map(|o| &o.key), false)?;
        if !lease.info()?.channel.transport.attached() {
            return Err(AccessError::Closed);
        }
        let wire = lease.wire.take().ok_or(AccessError::Closed)?;
        // Move responsibility for finish() to the slot. Only the borrowed permit
        // is suppressed; the mutex guard is released before returning to the caller.
        drop(lease.wire);
        std::mem::forget(lease.owner);
        let operation = Operation {
            wire,
            sent: owner.is_some(),
            delivered: false,
            commit: FirstWriteCommit::default(),
            ticket,
        };
        Ok(OwnedLease {
            slot: Arc::new(SharedOperationSlot {
                connection: self.clone(),
                gate: CancelGate::default(),
                state: Mutex::new(Some(operation)),
            }),
            owner,
        })
    }
}

impl OwnedCommand {
    /// Re-enter a paused response, already beyond the first write.
    /// # Errors
    /// Rejects a completed, busy or retired response.
    pub fn resume_owned(
        self: &Arc<Self>,
        ticket: Option<OperationSettlement>,
    ) -> Result<OwnedLease, AccessError> {
        if !self.active.load(Ordering::Acquire) {
            return Err(AccessError::Closed);
        }
        self.connection.acquire_owned(Some(self.clone()), ticket)
    }
}

impl SharedOperationSlot {
    /// Seal first, then claim immediately or hand off to the current short step.
    pub fn cancel(&self) {
        if self.gate.seal() {
            // Claim before waking a parked task. Its destructor must never
            // race ahead of the cancelling thread to redeem the ticket.
            self.settle(false);
            self.gate.wake_waiters();
        }
    }

    fn settle(&self, success: bool) {
        let mut guard = match self.state.try_lock() {
            Ok(g) => g,
            Err(TryLockError::WouldBlock) => return,
            Err(TryLockError::Poisoned(e)) => {
                self.connection.retire();
                e.into_inner()
            }
        };
        let Some(operation) = guard.take() else {
            return;
        };
        drop(guard);
        let reusable =
            (!operation.sent || (success && operation.delivered)) && !self.connection.is_closed();
        if reusable && let Ok(mut storage) = self.connection.wire.lock() {
            *storage = Some(operation.wire);
        } else {
            self.connection.retire();
            drop(operation.wire);
        }
        drop(WirePermit {
            connection: &self.connection,
        });
        if let Some(ticket) = operation.ticket {
            ticket(!self.connection.is_closed())
        }
    }

    fn step<T>(
        &self,
        work: impl FnOnce(&mut Operation) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| WireError::Malformed("invalid operation slot"))?;
        let result = if self.gate.cancelled() || self.connection.is_closed() {
            Err(cancelled())
        } else if let Some(op) = guard.as_mut() {
            work(op)
        } else {
            Err(cancelled())
        };
        drop(guard);
        // A failed try_lock by cancel always precedes this post-unlock check.
        if self.gate.cancelled() || self.connection.is_closed() {
            self.settle(false);
            return Err(cancelled());
        }
        result
    }

    async fn resume(&self, pending: Pending, budget: &mut IoBudget) -> Result<(), QueryError> {
        match pending {
            Pending::Wait(dir) => {
                let ready = std::future::poll_fn(|cx| {
                    match self.step(|op| Ok(op.wire.channel.transport.poll_ready(cx, dir))) {
                        Ok(poll) => {
                            poll.map_err(|e| QueryError::Channel(ChannelError::Transport(e.into())))
                        }
                        Err(e) => Poll::Ready(Err(e)),
                    }
                });
                self.gate
                    .wait(budget, Some(dir), ready)
                    .await
                    .map_err(ChannelError::from)??;
            }
            Pending::Control => self
                .gate
                .wait(budget, None, tokio::task::yield_now())
                .await
                .map_err(ChannelError::from)?,
            _ => return Err(WireError::Malformed("invalid command suspension").into()),
        }
        Ok(())
    }
}

fn cancelled() -> QueryError {
    ChannelError::Transport(std::io::Error::from(std::io::ErrorKind::Interrupted).into()).into()
}

impl Operation {
    fn commit(&mut self, connection: &Connection) -> Result<(), QueryError> {
        if self.sent {
            return Ok(());
        }
        self.sent = true;
        if self.commit.dirty == Some(true) {
            connection
                .facts
                .lock()
                .map_err(|_| WireError::Malformed("invalid session facts"))?
                .mark_changed();
        }
        if let Some(key) = self.commit.stream.take() {
            self.wire.owner = Some(key)
        }
        if let Some((index, id)) = self.commit.deferred.take() {
            let mut statements = connection
                .statement_releases
                .lock()
                .map_err(|_| WireError::Malformed("invalid deferred statements"))?;
            if statements.pending.get(index) != Some(&id) {
                return Err(WireError::Malformed("statement release changed").into());
            }
            statements.pending.remove(index);
            connection
                .releases_pending
                .store(!statements.pending.is_empty(), Ordering::Release);
        }
        Ok(())
    }

    fn begin(&mut self, resuming: bool) -> Result<(), QueryError> {
        if self.sent && !self.delivered && !resuming {
            return Err(WireError::Malformed("unfinished command").into());
        }
        if !resuming {
            if self.wire.owner.is_some() {
                return Err(WireError::Malformed("unread response").into());
            }
            self.commit = FirstWriteCommit::default();
            self.sent = false;
        } else if !self.sent || self.wire.owner.is_none() {
            return Err(WireError::Malformed("missing response owner").into());
        }
        self.delivered = false;
        Ok(())
    }

    fn pending(&mut self) -> Pending {
        std::mem::replace(&mut self.wire.channel.pending, Pending::Control)
    }
}

impl OwnedLease {
    /// Obtain cancellation authority before scheduling the future.
    #[must_use]
    pub fn slot(&self) -> Arc<SharedOperationSlot> {
        self.slot.clone()
    }

    /// Publish an unfinished response between calls or return a finished wire.
    /// # Errors
    /// Fails when cancellation already claimed this operation.
    pub fn finish(mut self) -> Result<Option<Arc<OwnedCommand>>, QueryError> {
        self.slot.step(|op| {
            if op.sent && !op.delivered {
                return Err(WireError::Malformed("incomplete command").into());
            }
            Ok(())
        })?;
        if !self.slot.gate.complete() {
            return Err(cancelled());
        }
        self.slot.settle(true);
        Ok(self.owner.take())
    }

    /// Drive a buffered query, including authorized LOCAL uploads.
    /// # Errors
    /// Preserves query, deadline, cancellation and file errors.
    pub async fn query_async(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
        gate: &AsyncBlockingGate,
        data: &[u8],
    ) -> Result<Response, QueryError> {
        self.advance_async(job, budget, gate, |job, c, b| {
            job.advance_with_data(c, b, data)
        })
        .await
    }

    /// Read one stream event under the existing response owner.
    /// # Errors
    /// Preserves stream errors and resumable resource pauses.
    pub async fn stream_async(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
        gate: &AsyncBlockingGate,
        limit: std::num::NonZeroUsize,
    ) -> Result<crate::result::text::StreamEvent, QueryError> {
        self.advance_async(job, budget, gate, |job, channel, budget| {
            job.advance_stream(channel, budget, limit)
        })
        .await
    }
    /// Skip streamed rows using the same response and remaining budget.
    /// # Errors
    /// Preserves transport, protocol and resource failures.
    pub async fn skip_async(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
        gate: &AsyncBlockingGate,
        remaining: &mut usize,
    ) -> Result<Option<crate::result::text::StreamEvent>, QueryError> {
        self.advance_async(job, budget, gate, |job, channel, budget| {
            job.advance_stream_skip(channel, budget, remaining)
        })
        .await
    }

    /// Drive a managed buffered CALL.
    /// # Errors
    /// Reports CALL protocol and transport failures.
    pub async fn managed_async(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
        gate: &AsyncBlockingGate,
    ) -> Result<crate::session::query::Managed<Response>, QueryError> {
        self.advance_async(job, budget, gate, Query::advance_managed)
            .await
    }
    /// Read a managed CALL stream event.
    /// # Errors
    /// Preserves server errors and resumable pauses.
    pub async fn managed_stream_async(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
        gate: &AsyncBlockingGate,
        limit: std::num::NonZeroUsize,
    ) -> Result<crate::session::query::Managed<crate::result::text::StreamEvent>, QueryError> {
        self.advance_async(job, budget, gate, |job, channel, budget| {
            job.advance_managed_stream(channel, budget, limit)
        })
        .await
    }

    /// Drive a bounded Query step such as managed CALL, stream read or skip.
    /// The callback must only invoke the corresponding native Query advance method.
    /// # Errors
    /// Preserves native exchange errors. Drop the lease on a terminal failure.
    async fn advance_async<T>(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
        gate: &AsyncBlockingGate,
        mut advance: impl FnMut(
            &mut Query,
            &mut Channel,
            &mut IoBudget,
        ) -> Result<ControlStep<T>, QueryError>,
    ) -> Result<T, QueryError> {
        let connection = &self.slot.connection;
        self.slot.step(|op| {
            if !job.starting()
                && !job
                    .response_key
                    .as_ref()
                    .zip(op.wire.owner.as_ref())
                    .is_some_and(|(expected, actual)| Arc::ptr_eq(expected, actual))
            {
                return Err(WireError::Malformed("query does not own this response").into());
            }
            op.begin(!job.starting())
        })?;
        loop {
            budget.check().map_err(ChannelError::from)?;
            let (step, pending) = self.slot.step(|op| {
                if job.starting() && op.commit.dirty.is_none() {
                    let facts = connection
                        .facts
                        .lock()
                        .map_err(|_| WireError::Malformed("invalid session facts"))?;
                    if let Some(id) = job.statement_id() {
                        job.execution = op.wire.cache.execution().filter(|e| e.1 == id);
                    }
                    if let ControlStep::Ready(dirty) =
                        job.classify(&facts, op.wire.cache.active().as_slice())
                    {
                        op.commit.dirty = Some(dirty);
                        op.commit.stream = Some(Arc::new(()));
                    }
                    return Ok((ControlStep::Control, Pending::Control));
                }
                let result = advance(job, &mut op.wire.channel, budget);
                if job.progress() != RequestProgress::NotSent && !op.sent {
                    op.commit(connection)?;
                    if let Some(key) = &op.wire.owner {
                        job.response_key = Some(key.clone());
                        self.owner = Some(Arc::new(OwnedCommand {
                            connection: connection.clone(),
                            key: key.clone(),
                            active: AtomicBool::new(true),
                        }));
                    }
                }
                if let Err(QueryError::Result(crate::result::text::ResultError::Server(server))) =
                    &result
                    && matches!(server.error_code(), 1243 | 1615)
                    && let Some(execution) = job.execution
                {
                    op.wire.cache.invalidate(execution);
                }
                op.delivered = matches!(
                    result,
                    Ok(ControlStep::Ready(_)) | Err(QueryError::Paused(_))
                ) || job.received_server_err();
                if job.is_finished()
                    && let Some(owner) = self.owner.take()
                {
                    owner.active.store(false, Ordering::Release);
                    job.response_key = None;
                    op.wire.owner = None;
                }
                Ok((result?, op.pending()))
            })?;
            if let ControlStep::Ready(value) = step {
                return Ok(value);
            }
            if matches!(pending, Pending::FileRead) {
                job.upload()
                    .ok_or(WireError::Malformed("missing LOCAL upload"))?
                    .read_async(budget, gate, &self.slot.gate)
                    .await?;
            } else {
                self.slot.resume(pending, budget).await?
            }
        }
    }

    /// Prepare and register a server statement on this connection.
    /// # Errors
    /// Returns observation, wire or server failures.
    pub async fn prepare_async(
        &mut self,
        job: &mut Prepare,
        budget: &mut IoBudget,
    ) -> Result<Statement, QueryError> {
        self.slot.step(|op| op.begin(false))?;
        loop {
            let (step, pending) = self.slot.step(|op| {
                let result = PrepareIo {
                    connection: &self.slot.connection,
                    cache: &mut op.wire.cache,
                    channel: &mut op.wire.channel,
                }
                .advance(job, budget);
                op.delivered =
                    matches!(result, Ok(ControlStep::Ready(_))) || job.received_server_err();
                op.sent |= job.progress() != RequestProgress::NotSent;
                Ok((result?, op.pending()))
            })?;
            if let ControlStep::Ready(statement) = step {
                return Ok(statement);
            }
            self.slot.resume(pending, budget).await?;
        }
    }

    /// Send the next deferred release, leaving its ID queued through staging.
    /// # Errors
    /// Returns queue and statement-close failures.
    pub async fn release_async(
        &mut self,
        budget: &mut IoBudget,
    ) -> Result<Option<u32>, QueryError> {
        let connection = &self.slot.connection;
        let Some((id, mut job)) = self.slot.step(|op| {
            op.begin(false)?;
            let statements = connection
                .statement_releases
                .lock()
                .map_err(|_| WireError::Malformed("invalid deferred statements"))?;
            let Some(&id) = statements.pending.last() else {
                return Ok(None);
            };
            op.commit.deferred = Some((statements.pending.len() - 1, id));
            Ok(Some((
                id,
                crate::protocol::prepared::Close::new_control(id, op.wire.max_send)?,
            )))
        })?
        else {
            return Ok(None);
        };
        self.slot.resume(Pending::Control, budget).await?;
        loop {
            let (step, pending) = self.slot.step(|op| {
                let result = StatementCloseIo {
                    cache: &mut op.wire.cache,
                    channel: &mut op.wire.channel,
                }
                .advance(&mut job, budget);
                op.delivered = matches!(result, Ok(ControlStep::Ready(())));
                if job.has_started() {
                    op.commit(connection)?
                }
                Ok((result?, op.pending()))
            })?;
            if let ControlStep::Ready(()) = step {
                return Ok(Some(id));
            }
            self.slot.resume(pending, budget).await?;
        }
    }

    /// Send QUIT and retire locally, including on failure.
    /// # Errors
    /// Preserves the first framing, deadline or socket error.
    pub async fn close_async(self, budget: &mut IoBudget) -> Result<(), QueryError> {
        let mut sender = self.slot.step(|op| {
            op.begin(false)?;
            op.sent = true;
            op.wire.channel.new_command()?;
            Ok(MessageWriter::new(1, op.wire.max_send)?)
        })?;
        loop {
            let (step, pending) = self.slot.step(|op| {
                let step = CloseIo {
                    channel: &mut op.wire.channel,
                    sender: &mut sender,
                }
                .advance(budget)
                .map_err(|e| match e {
                    CloseError::Channel(error) => QueryError::Channel(error),
                    _ => WireError::Malformed("invalid close state").into(),
                })?;
                Ok((step, op.pending()))
            })?;
            if let ControlStep::Ready(()) = step {
                return Ok(());
            }
            self.slot.resume(pending, budget).await?;
        }
    }
}

impl Drop for OwnedLease {
    fn drop(&mut self) {
        if self.slot.gate.complete() || self.slot.state.is_poisoned() {
            self.slot.settle(false)
        }
    }
}

#[cfg(test)]
#[path = "async_tests.rs"]
mod tests;
