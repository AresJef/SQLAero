//! Revocable command ownership. No socket reference survives a pending poll.
use super::*;
use crate::session::query::RequestProgress;
use crate::transport::asynchronous::{AsyncBlockingGate, CancelGate};
use crate::transport::channel::Pending;
use std::task::Poll;

/// Unique settlement callback. The default boolean reports wire restoration.
/// Tracked leases also distinguish cancellation from ordinary retirement.
pub type OperationSettlement<T = bool> = Box<dyn FnOnce(T) + Send>;

/// Final disposition of the wire when the lease releases its permit.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// The connection can accept another command.
    Restored,
    /// A failure or external close retired the connection.
    Failed,
    /// Revocation retired an unfinished exchange.
    Cancelled,
}

impl Disposition {
    /// Whether the wire remains usable.
    #[must_use]
    pub fn restored(self) -> bool {
        self == Self::Restored
    }

    /// Whether cancellation forced physical retirement.
    #[must_use]
    pub fn cancelled(self) -> bool {
        self == Self::Cancelled
    }
}

enum Ticket {
    Wire(OperationSettlement),
    Tracked(OperationSettlement<Disposition>),
}

#[derive(Default)]
struct FirstWriteCommit {
    dirty: Option<bool>,
    stream: Option<Arc<()>>,
    deferred: Option<(usize, u32)>,
}

struct Operation {
    wire: WireSession,
    target: Option<Arc<AtomicBool>>,
    cleanup_pending: Option<Arc<AtomicBool>>,
    sent: bool,
    healthy: bool,
    delivered: bool,
    commit: FirstWriteCommit,
    ticket: Option<Ticket>,
}

/// Shared cancellation handle. The slot contains the only movable wire.
pub struct SharedOperationSlot {
    connection: Arc<Connection>,
    gate: CancelGate,
    fault: AtomicBool,
    driver: Mutex<Option<DriverState>>,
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
        self.acquire_owned(None, ticket.map(Ticket::Wire))
    }

    /// Acquire or resume a lease with a single callback for all terminal outcomes.
    /// # Errors
    /// Rejects a foreign, finished, busy or retired command.
    pub fn try_owned_tracked(
        self: &Arc<Self>,
        owner: Option<&Arc<OwnedCommand>>,
        ticket: OperationSettlement<Disposition>,
    ) -> Result<OwnedLease, AccessError> {
        if owner.is_some_and(|command| !Arc::ptr_eq(&command.connection, self)) {
            return Err(AccessError::Closed);
        }
        self.acquire_owned(owner.cloned(), Some(Ticket::Tracked(ticket)))
    }

    fn acquire_owned(
        self: &Arc<Self>,
        owner: Option<Arc<OwnedCommand>>,
        ticket: Option<Ticket>,
    ) -> Result<OwnedLease, AccessError> {
        if owner
            .as_ref()
            .is_some_and(|command| !command.active.load(Ordering::Acquire))
        {
            return Err(AccessError::Closed);
        }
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
            target: None,
            cleanup_pending: None,
            sent: owner
                .as_ref()
                .is_some_and(|command| command.response_pending),
            healthy: true,
            delivered: false,
            commit: FirstWriteCommit::default(),
            ticket,
        };
        Ok(OwnedLease {
            slot: Arc::new(SharedOperationSlot {
                connection: self.clone(),
                gate: CancelGate::default(),
                fault: AtomicBool::new(false),
                driver: Mutex::default(),
                state: Mutex::new(Some(operation)),
            }),
            owner,
        })
    }
}

impl OwnedCommand {
    /// Re-enter an unread response or an exclusive gap between commands.
    /// # Errors
    /// Rejects a completed, busy or retired response.
    pub fn resume_owned(
        self: &Arc<Self>,
        ticket: Option<OperationSettlement>,
    ) -> Result<OwnedLease, AccessError> {
        self.connection
            .acquire_owned(Some(self.clone()), ticket.map(Ticket::Wire))
    }
}

#[derive(Default)]
struct DriverState {
    settlement: Option<bool>,
}

/// Exclusive runtime ownership through suspension, destruction and completion.
pub struct DriverGuard(Arc<SharedOperationSlot>);

impl Drop for DriverGuard {
    fn drop(&mut self) {
        let slot = &self.0;
        if std::thread::panicking() {
            slot.mark_failed();
        }
        let pending = slot
            .driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(success) = pending.and_then(|state| state.settlement) {
            slot.settle(success);
        }
    }
}

impl SharedOperationSlot {
    /// Defer settlement until the exclusive driver has relinquished all work.
    /// Cancellation still seals immediately and never waits for the driver.
    #[must_use]
    pub fn driver(self: &Arc<Self>) -> DriverGuard {
        *self
            .driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(DriverState::default());
        DriverGuard(self.clone())
    }

    #[cfg(test)]
    fn drive<T>(self: &Arc<Self>, action: impl FnOnce() -> T) -> T {
        let _guard = self.driver();
        action()
    }

    fn mark_failed(&self) {
        self.fault.store(true, Ordering::Release);
        self.connection.retire();
    }

    /// Seal the failed operation and retire its physical session before release.
    pub fn retire_failed(&self) {
        self.mark_failed();
        self.gate.seal();
        self.settle(false);
        self.gate.wake_waiters();
    }

    /// Whether an unexpected driver fault retired this lease.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.fault.load(Ordering::Acquire)
    }

    /// Seal first, then claim immediately or hand off to the current short step.
    pub fn cancel(&self) {
        if self.gate.seal() {
            // Claim before waking a parked task. Its destructor must never
            // race ahead of the cancelling thread to redeem the ticket.
            self.settle(false);
            self.gate.wake_waiters();
        }
    }

    // Called by the exclusive driver after its current step has unwound.
    // A concurrent cancellation that sealed first owns settlement instead.
    fn abort_failed(&self) {
        if std::thread::panicking() {
            self.retire_failed();
        } else if self.gate.complete() || self.state.is_poisoned() {
            self.settle(false);
        }
    }

    fn settle(&self, success: bool) {
        if std::thread::panicking() {
            self.mark_failed();
        }
        let mut guard = match self.state.try_lock() {
            Ok(g) => g,
            Err(TryLockError::WouldBlock) => return,
            Err(TryLockError::Poisoned(e)) => {
                self.mark_failed();
                e.into_inner()
            }
        };
        let Some(operation) = guard.as_ref() else {
            return;
        };
        if self.driver.is_poisoned() || self.connection.wire.is_poisoned() {
            self.mark_failed();
        }
        let reusable = !self.failed()
            && operation.healthy
            && (success
                || !operation
                    .cleanup_pending
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Acquire)))
            && (!operation.sent || (success && operation.delivered))
            && !self.connection.is_closed();
        // A cancelled sent exchange can be destroyed immediately. Only
        // restoration can transfer the socket to a new physical generation.
        if reusable
            && let Some(driver) = self
                .driver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
        {
            driver.settlement.get_or_insert(success);
            // The last driver may retry settlement immediately after taking
            // its lock. Release the operation before handing that lock back.
            drop(guard);
            return;
        }
        let Some(operation) = guard.take() else {
            return;
        };
        let cancelled = self.gate.cancelled() && !self.connection.is_closed();
        drop(guard);
        let permit = WirePermit {
            connection: &self.connection,
        };
        if reusable && let Ok(mut storage) = self.connection.wire.lock() {
            *storage = Some(operation.wire);
        } else {
            self.connection.retire();
            drop(operation.wire);
        }
        drop(permit);
        if let Some(ticket) = operation.ticket {
            let disposition = if self.failed() {
                Disposition::Failed
            } else if !self.connection.is_closed() {
                Disposition::Restored
            } else if cancelled {
                Disposition::Cancelled
            } else {
                Disposition::Failed
            };
            let notify = move || match ticket {
                Ticket::Wire(callback) => callback(disposition.restored()),
                Ticket::Tracked(callback) => callback(disposition),
            };
            if std::thread::panicking() {
                // Keep the original unwind authoritative even if cleanup fails.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(notify));
            } else {
                notify();
            }
        }
    }

    fn step<T>(
        &self,
        work: impl FnOnce(&mut Operation) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        if self.driver.is_poisoned() {
            self.mark_failed();
            return Err(WireError::Poisoned.into());
        }
        let mut guard = self.state.lock().map_err(|_| {
            self.mark_failed();
            WireError::Poisoned
        })?;
        let result = if self.gate.cancelled() || self.connection.is_closed() {
            Err(cancelled())
        } else if let Some(op) = guard.as_mut() {
            let result = work(op);
            if let Err(error) = &result
                && (matches!(
                    error,
                    QueryError::Wire(WireError::Poisoned)
                        | QueryError::Channel(ChannelError::Wire(WireError::Poisoned))
                ) || (!op.wire.channel.discarded_unsent_command()
                    && fatal_channel_error(error)))
            {
                op.healthy = false;
            }
            result
        } else {
            Err(cancelled())
        };
        let failed = guard.as_ref().is_some_and(|op| !op.healthy);
        drop(guard);
        if failed {
            self.settle(false);
            return result;
        }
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
                    match self.step(|op| match op.wire.channel.transport.poll_ready(cx, dir) {
                        Poll::Ready(Err(e)) => Err(ChannelError::Transport(e.into()).into()),
                        other => Ok(other.map(|_| Ok(()))),
                    }) {
                        Ok(poll) => poll,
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

// NotSent describes framing progress only. A failed descriptor, TLS engine
// or codec cannot be put back even if the first write accepted no bytes.
fn fatal_channel_error(error: &QueryError) -> bool {
    use crate::transport::socket::TransportError;
    match error {
        QueryError::Channel(
            ChannelError::Timeout(_) | ChannelError::Transport(TransportError::Timeout(_)),
        ) => false,
        QueryError::Channel(_)
        | QueryError::Wire(WireError::Io(_) | WireError::Decode(_) | WireError::Sequence { .. }) => {
            true
        }
        _ => false,
    }
}

fn available<'a, T>(
    connection: &Connection,
    lock: &'a Mutex<T>,
) -> Result<Option<MutexGuard<'a, T>>, QueryError> {
    match lock.try_lock() {
        Ok(guard) => Ok(Some(guard)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Poisoned(_)) => Err(connection.poisoned().into()),
    }
}

impl Operation {
    fn begin(&mut self, resuming: bool) -> Result<(), QueryError> {
        if self.sent && !self.delivered && !resuming {
            return Err(WireError::Malformed("unfinished command").into());
        }
        if !resuming {
            // An unsent reservation keeps its key until the first write.
            if self.sent && self.wire.owner.is_some() {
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

    /// Reserve the wire between a completed CALL and its private requests.
    /// # Errors
    /// Rejects an unread response, incomplete command or cancelled operation.
    pub fn pause_between_commands(&mut self) -> Result<(), QueryError> {
        self.slot.step(|op| {
            op.begin(false)?;
            if op.wire.owner.is_none() {
                let key = Arc::new(());
                op.wire.owner = Some(key.clone());
                self.owner = Some(Arc::new(OwnedCommand {
                    connection: self.slot.connection.clone(),
                    key,
                    response_pending: false,
                    active: AtomicBool::new(true),
                }));
            }
            Ok(())
        })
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

    /// Stage another request under the same exclusive permit before the host
    /// can suspend for its write barrier. The previous command's confirmed
    /// facts stay published, but cancellation now concerns the unsent request.
    /// # Errors
    /// Rejects an unfinished response, lost slot or cancelled operation.
    pub fn stage_next_command(&mut self) -> Result<(), QueryError> {
        self.slot.step(|operation| operation.begin(false))
    }

    /// Publish the next Query first write to its host result owner. Control
    /// traffic and preparation never consume this marker.
    /// # Errors
    /// Returns cancellation if the operation has already settled.
    pub fn observe_target(&mut self, marker: Arc<AtomicBool>) -> Result<(), QueryError> {
        self.slot.step(|op| {
            op.target = Some(marker);
            Ok(())
        })
    }

    /// Reject cancellation recovery between private session mutations and
    /// their confirmed cleanup, even if the next request is still unsent.
    /// # Errors
    /// Returns cancellation if the operation has already settled.
    pub fn guard_cleanup(&mut self, pending: Arc<AtomicBool>) -> Result<(), QueryError> {
        self.slot.step(|op| {
            op.cleanup_pending = Some(pending);
            Ok(())
        })
    }

    /// Temporarily move the physical plan cache out of the operation slot.
    /// Host binding may reenter the runtime and must never hold the slot lock.
    /// # Errors
    /// Returns cancellation if the operation has already settled.
    pub fn with_cache<T>(
        &mut self,
        use_cache: impl FnOnce(&mut crate::session::cache::Cache) -> T,
    ) -> Result<T, QueryError> {
        let mut cache = self
            .slot
            .step(|op| Ok(std::mem::take(&mut op.wire.cache)))?;
        let value = use_cache(&mut cache);
        self.slot.step(|op| {
            op.wire.cache = cache;
            Ok(())
        })?;
        Ok(value)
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
        self.advance_async(job, budget, gate, |job, channel, budget| {
            job.advance_with_data(channel, budget, data)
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
        advance: impl FnMut(
            &mut Query,
            &mut Channel,
            &mut IoBudget,
        ) -> Result<ControlStep<T>, QueryError>,
    ) -> Result<T, QueryError> {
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
        struct LocalGuard<'a> {
            job: &'a mut Query,
            lease: &'a mut OwnedLease,
            delivered: bool,
        }
        impl Drop for LocalGuard<'_> {
            fn drop(&mut self) {
                if !self.delivered && self.job.abort_local() {
                    self.lease.slot.abort_failed();
                }
            }
        }
        let mut guard = LocalGuard {
            job,
            lease: self,
            delivered: false,
        };
        let result = guard
            .lease
            .drive_query(guard.job, budget, gate, advance)
            .await;
        guard.delivered = result.is_ok();
        result
    }

    async fn drive_query<T>(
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
        loop {
            budget.check().map_err(ChannelError::from)?;
            let (step, pending) = self.slot.step(|op| {
                if job.starting() && op.commit.dirty.is_none() {
                    let Some(facts) = available(connection, &connection.facts)? else {
                        return Ok((ControlStep::Control, Pending::Control));
                    };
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
                // Acquire the commit target before entering the writer. A busy
                // observer delays the first write, never post-write retirement.
                let dirty = if !op.sent && op.commit.dirty == Some(true) {
                    let Some(facts) = available(connection, &connection.facts)? else {
                        return Ok((ControlStep::Control, Pending::Control));
                    };
                    Some(facts)
                } else {
                    None
                };
                if self.slot.gate.cancelled() {
                    return Ok((ControlStep::Control, Pending::Control));
                }
                let result = advance(job, &mut op.wire.channel, budget);
                if job.progress() != RequestProgress::NotSent && !op.sent {
                    op.sent = true;
                    if let Some(target) = op.target.take() {
                        target.store(true, Ordering::Release);
                    }
                    if let Some(mut facts) = dirty {
                        facts.mark_changed()
                    }
                    if let Some(reservation) = self.owner.take() {
                        reservation.active.store(false, Ordering::Release);
                    }
                    op.wire.owner = op.commit.stream.take();
                    if let Some(key) = &op.wire.owner {
                        job.response_key = Some(key.clone());
                        self.owner = Some(Arc::new(OwnedCommand {
                            connection: connection.clone(),
                            key: key.clone(),
                            response_pending: true,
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
                job.read_local_async(budget, gate, &self.slot.gate).await?;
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
            let observed = match available(&self.slot.connection, &self.slot.connection.facts)? {
                Some(facts) => matches!(job.observe(&facts), ControlStep::Ready(())),
                None => false,
            };
            if observed {
                break;
            }
            self.slot.resume(Pending::Control, budget).await?;
        }
        loop {
            let (step, pending) = self.slot.step(|op| {
                budget.check().map_err(ChannelError::from)?;
                let result = PrepareIo {
                    connection: &self.slot.connection,
                    cache: &mut op.wire.cache,
                    channel: &mut op.wire.channel,
                }
                .advance_observed(job, budget);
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
        self.slot.step(|op| op.begin(false))?;
        // Move one-shot and evicted handles to the same revocable queue
        // as other deferred releases before staging a CLOSE frame.
        self.slot.step(|op| {
            while let Some(id) = op.wire.cache.release() {
                if !connection.defer_statement(id) {
                    return Err(cancelled());
                }
            }
            Ok(())
        })?;
        let (index, id) = loop {
            let entry = available(connection, &connection.statement_releases)?.map(|s| {
                s.pending
                    .iter()
                    .enumerate()
                    .next_back()
                    .map(|(i, id)| (i, *id))
            });
            match entry {
                Some(Some(entry)) => break entry,
                Some(None) => return Ok(None),
                None => self.slot.resume(Pending::Control, budget).await?,
            }
        };
        let mut job = self.slot.step(|op| {
            op.commit.deferred = Some((index, id));
            Ok(crate::protocol::prepared::Close::new_control(
                id,
                op.wire.max_send,
            )?)
        })?;
        self.slot.resume(Pending::Control, budget).await?;
        loop {
            let (step, pending) = self.slot.step(|op| {
                let queue = if let Some((index, id)) = op.commit.deferred {
                    let Some(statements) = available(connection, &connection.statement_releases)?
                    else {
                        return Ok((ControlStep::Control, Pending::Control));
                    };
                    if statements.pending.get(index) != Some(&id) {
                        return Err(WireError::Malformed("statement release changed").into());
                    }
                    Some(statements)
                } else {
                    None
                };
                if self.slot.gate.cancelled() {
                    return Ok((ControlStep::Control, Pending::Control));
                }
                let result = StatementCloseIo {
                    cache: &mut op.wire.cache,
                    channel: &mut op.wire.channel,
                }
                .advance(&mut job, budget);
                op.delivered = matches!(result, Ok(ControlStep::Ready(())));
                if job.has_started()
                    && let Some(mut statements) = queue
                {
                    op.sent = true;
                    op.commit.deferred = None;
                    statements.pending.remove(index);
                    if statements.pending.is_empty() {
                        statements.pending = Vec::new();
                        connection.releases_pending.store(false, Ordering::Release);
                    }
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
        self.slot.abort_failed();
    }
}

#[cfg(test)]
#[path = "async_tests.rs"]
mod tests;

#[cfg(test)]
mod pause_tests {
    use super::*;
    use crate::transport::socket::Transport;
    use std::net::TcpListener;

    #[test]
    fn poisoned_unsent_operation_cannot_restore_a_checkout() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let transport = Transport::tcp_async(listener.local_addr().unwrap(), None)
                    .await
                    .unwrap();
                let connection =
                    super::super::tests::connection_with_channel(Channel::new(transport, false));
                let (send, received) = std::sync::mpsc::channel();
                let lease = connection
                    .try_owned_tracked(None, Box::new(move |outcome| send.send(outcome).unwrap()))
                    .unwrap();
                let slot = lease.slot();
                let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _facts = connection.facts.lock().unwrap();
                    panic!("poison facts before first write");
                }));
                assert!(panic.is_err());
                let result = slot.step(|op| {
                    assert!(!op.sent);
                    available(&connection, &connection.facts).map(drop)
                });
                assert!(matches!(result, Err(QueryError::Wire(WireError::Poisoned))));
                assert!(connection.is_closed());
                drop(lease);
                assert!(matches!(received.try_recv(), Ok(Disposition::Failed)));
                assert!(received.try_recv().is_err());
            });
    }

    #[test]
    fn first_terminal_cause_owns_sent_retirement() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                for cancelled in [false, true] {
                    let transport = Transport::tcp_async(listener.local_addr().unwrap(), None)
                        .await
                        .unwrap();
                    let connection = super::super::tests::connection_with_channel(Channel::new(
                        transport, false,
                    ));
                    let (send, received) = std::sync::mpsc::channel();
                    let ticket: OperationSettlement<Disposition> =
                        Box::new(move |outcome| send.send(outcome).unwrap());
                    let lease = connection.try_owned_tracked(None, ticket).unwrap();
                    let slot = lease.slot();
                    slot.step(|op| {
                        op.sent = true;
                        Ok(())
                    })
                    .unwrap();
                    if cancelled {
                        slot.cancel();
                    }
                    slot.abort_failed();
                    slot.cancel();
                    drop(lease);
                    assert!(connection.is_closed());
                    let expected = if cancelled {
                        Disposition::Cancelled
                    } else {
                        Disposition::Failed
                    };
                    assert!(received.try_recv().unwrap() == expected);
                    assert!(received.try_recv().is_err());
                }
            });
    }

    #[test]
    fn parked_reset_is_revocable_before_driver_construction() {
        use crate::session::initialize::{Initialize, Options};
        use crate::transport::deadline::TimeoutKind;
        use std::io::Read;
        use std::time::Duration;

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let transport = Transport::tcp_async(listener.local_addr().unwrap(), None)
                    .await
                    .unwrap();
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let connection =
                    super::super::tests::connection_with_channel(Channel::new(transport, false));
                let physical = connection
                    .try_close_command()
                    .unwrap()
                    .take_physical()
                    .unwrap()
                    .unwrap();
                let options = Options {
                    encoding: crate::charset::resolve(None, None).unwrap(),
                    autocommit: true,
                    sql_mode: None,
                    server_timeouts: [None, None, None, None],
                    result_memory_limit: 65536,
                };
                let budget = IoBudget::new(TimeoutKind::Connect, None, None, None);
                let mut setup =
                    Initialize::reset(physical.value, options, Some(b"fixture"), budget).unwrap();
                let cancel = CancelGate::default();
                setup.park_reset(&cancel).unwrap();
                cancel.cancel();
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
                drop(setup);
            });
    }

    #[test]
    fn between_commands_restores_wire_and_resumes_unsent() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let transport = Transport::tcp_async(listener.local_addr().unwrap(), None)
                    .await
                    .unwrap();
                let connection =
                    super::super::tests::connection_with_channel(Channel::new(transport, false));
                let mut lease = connection.try_owned(None).unwrap();
                lease.pause_between_commands().unwrap();
                let owner = lease.finish().unwrap().unwrap();
                assert!(matches!(connection.try_command(), Err(AccessError::Busy)));
                assert!(connection.try_close_command().unwrap().has_owned_response());
                let mut resumed = connection
                    .try_owned_tracked(
                        Some(&owner),
                        Box::new(|outcome| {
                            assert!(outcome.restored());
                            assert!(!outcome.cancelled());
                        }),
                    )
                    .unwrap();
                resumed.stage_next_command().unwrap();
                resumed
                    .slot
                    .step(|op| {
                        assert!(!op.sent);
                        Ok(())
                    })
                    .unwrap();
                resumed.slot().cancel();
                assert!(!connection.is_closed());
                assert!(matches!(connection.try_command(), Err(AccessError::Busy)));
                drop(resumed);
                drop(owner);
                assert!(connection.is_closed());
            });
    }
}
