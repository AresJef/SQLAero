//! Immediate command ownership and separately accessible confirmed local facts.

use super::connect::ServerMetadata;
use super::initialize::Ready;
use super::query::{Query, QueryError};
use super::state::{ExecutionContext, Facts};
use crate::pool::{Entry, Timing};
use crate::protocol::framing::{MessageWriter, WireError};
use crate::protocol::prepared::{Prepare, Statement};
use crate::result::lifecycle::Lifecycle;
use crate::result::text::Response;
use crate::transport::channel::{Channel, ChannelError, ControlStep};
use crate::transport::deadline::IoBudget;
use mysql_common::constants::CapabilityFlags;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};

/// The live protocol owner, accessible only under the connection command lease.
pub struct WireSession {
    pub(super) cache: super::cache::Cache,
    /// Same owned socket, TLS and protocol sequence context.
    pub channel: Channel,
    /// Actual negotiated capabilities.
    pub capabilities: CapabilityFlags,
    /// Minimum confirmed server/client/protocol logical-send limit.
    pub max_send: usize,
    /// Client logical-receive limit.
    pub max_receive: usize,
    owner: Option<Arc<()>>,
    unobserved: bool,
}

/// A local ownership/lifecycle failure, mapped to the declared Interface family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AccessError {
    /// Another server command currently owns this connection.
    #[error("connection is busy executing another command")]
    Busy,
    /// The local connection was irreversibly disabled or closed.
    #[error("connection is closed or unusable")]
    Closed,
    /// An unexpected native panic invalidated protected protocol state.
    #[error("connection state was invalidated by a native failure")]
    Poisoned,
}

/// Assets that survive a change of logical checkout owner.
pub struct Physical {
    /// Exclusive protocol transport.
    pub(super) wire: WireSession,
    /// Immutable identity shared with old diagnostics.
    pub metadata: Arc<ServerMetadata>,
    /// Live confirmed state and delivery baseline.
    pub facts: Facts,
    /// Server handles awaiting release at a safe boundary.
    pub statement_releases: Vec<u32>,
}

impl Physical {
    /// Immutable limits and capabilities for constructing pool jobs.
    #[must_use]
    pub fn wire(&self) -> &WireSession {
        &self.wire
    }

    /// Observe and apply each buffered result while the session is detached.
    /// # Errors
    /// Discard the physical owner on any failed exchange.
    pub fn advance_query(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Response>, QueryError> {
        if matches!(job.observe(&mut self.facts, &[]), ControlStep::Control) {
            return Ok(ControlStep::Control);
        }
        let step = job.advance(&mut self.wire.channel, budget)?;
        if let ControlStep::Ready(response) = &step {
            self.facts.apply(response.completion())?;
        }
        Ok(step)
    }
}

#[derive(Default)]
struct Statements {
    pending: Vec<u32>,
}

/// Movable session, including its original pool clocks.
pub type PhysicalSession = Entry<Physical>;

/// One host settlement ticket. A deferred winner runs after releasing the wire.
pub type Settlement = Arc<dyn Fn(Option<PhysicalSession>) + Send + Sync>;

/// Only one participant can receive the cleanup ticket.
#[expect(
    clippy::large_enum_variant,
    reason = "retirement must move the wire without an infallible heap allocation"
)]
pub enum Claim {
    /// The caller now owns disposal and slot settlement, even after wire loss.
    Claimed(Option<PhysicalSession>),
    /// The final permit holder or another marker owns settlement.
    Deferred,
}

/// Shared native connection identity. The wire mutex is never used for a
/// different Cursor's buffered fetch or for immutable metadata reads.
pub struct Connection {
    wire: Mutex<Option<WireSession>>,
    lifecycle: Lifecycle,
    /// Immutable received metadata, still available after close.
    pub metadata: Arc<ServerMetadata>,
    timing: Timing,
    settlement: OnceLock<Mutex<Option<Settlement>>>,
    claimed: AtomicBool,
    /// One authoritative set of confirmed facts. Borrow briefly and release
    /// before invoking Python or waiting for network I/O.
    pub facts: Mutex<Facts>,
    reference: Mutex<Option<ExecutionContext>>,
    statement_releases: Mutex<Statements>,
    releases_pending: AtomicBool,
    /// Shared capacity ownership for all live native results and snapshots.
    pub result_pool: std::sync::Arc<crate::memory::Pool>,
}

impl Connection {
    /// Move a completely initialized session into its shared command owner.
    /// The connection-establishment budget is dropped, not reused for commands.
    #[must_use]
    pub fn new(ready: Ready) -> Self {
        Self::with_result_limit(ready, 512 * 1024 * 1024)
    }

    /// Keep one aggregate result limit for the connection's entire lifetime.
    #[must_use]
    pub fn with_result_limit(ready: Ready, total_result_memory_limit: usize) -> Self {
        Self::with_retained_budget(ready, total_result_memory_limit).0
    }

    /// Move the ready transport into its native owner while retaining the
    /// original establishment deadline for approved user initialization SQL.
    /// No timeout is restarted; all earlier establishment work remains charged.
    #[must_use]
    pub fn with_retained_budget(
        ready: Ready,
        total_result_memory_limit: usize,
    ) -> (Self, crate::transport::deadline::IoBudget) {
        let authenticated = ready.transport;
        let budget = authenticated.budget;
        let wire = WireSession {
            cache: ready.cache,
            channel: authenticated.channel,
            capabilities: authenticated.capabilities,
            max_send: authenticated
                .max_send
                .min(ready.confirmed.server_packet_limit),
            max_receive: authenticated.max_receive,
            owner: None,
            unobserved: false,
        };
        let mut facts =
            Facts::from_handshake(ready.confirmed, &authenticated.metadata, ready.delivery);
        facts.multi_statements = Some(
            authenticated
                .capabilities
                .contains(crate::protocol::CapabilityFlags::CLIENT_MULTI_STATEMENTS),
        );
        let reference = facts.execution_context(wire.max_send).ok();
        (
            Self {
                wire: Mutex::new(Some(wire)),
                lifecycle: Lifecycle::default(),
                metadata: Arc::new(authenticated.metadata),
                timing: Timing::new(std::time::Instant::now(), None, 0),
                settlement: OnceLock::new(),
                claimed: AtomicBool::new(false),
                facts: Mutex::new(facts),
                reference: Mutex::new(reference),
                statement_releases: Mutex::default(),
                releases_pending: AtomicBool::new(false),
                result_pool: crate::memory::Pool::new(total_result_memory_limit),
            },
            budget,
        )
    }

    /// Attach the original lifetime sample before publishing a new checkout.
    pub fn set_timing(&mut self, timing: Timing) {
        self.timing = timing
    }

    /// Create a fresh command identity and result accounting domain.
    #[must_use]
    pub fn from_physical(session: PhysicalSession, limit: usize) -> Self {
        let Physical {
            wire,
            metadata,
            facts,
            statement_releases,
        } = session.value;
        let reference = facts.execution_context(wire.max_send).ok();
        Self {
            wire: Mutex::new(Some(wire)),
            metadata,
            facts: Mutex::new(facts),
            lifecycle: Lifecycle::default(),
            reference: Mutex::new(reference),
            releases_pending: AtomicBool::new(!statement_releases.is_empty()),
            statement_releases: Mutex::new(Statements {
                pending: statement_releases,
            }),
            result_pool: crate::memory::Pool::new(limit),
            timing: session.timing,
            settlement: OnceLock::new(),
            claimed: AtomicBool::new(false),
        }
    }

    fn poisoned(&self) -> WireError {
        self.retire();
        WireError::Poisoned
    }

    /// Borrow confirmed session facts while holding the short native guard.
    ///
    /// # Errors
    /// A poisoned guard retires the session before reporting the failure.
    pub fn lock_facts(&self) -> Result<MutexGuard<'_, Facts>, WireError> {
        self.facts.lock().map_err(|poison| {
            drop(poison);
            self.poisoned()
        })
    }

    fn detach(&self, mut wire: WireSession) -> Result<PhysicalSession, WireError> {
        wire.channel.trim_idle_compression();
        let mut facts = self.facts.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => WireError::Malformed("facts unavailable during handoff"),
            TryLockError::Poisoned(_) => self.poisoned(),
        })?;
        let snapshot = facts.snapshot()?;
        let mut releases = self
            .statement_releases
            .lock()
            .map_err(|_| self.poisoned())?;
        wire.cache.handoff(&mut releases.pending);
        Ok(Entry {
            timing: self.timing,
            value: Physical {
                wire,
                metadata: Arc::clone(&self.metadata),
                facts: std::mem::replace(&mut *facts, snapshot),
                statement_releases: std::mem::take(&mut releases.pending),
            },
        })
    }

    /// Seal immediately. The first marker installs the only settlement ticket.
    /// If already idle, the caller settles directly. Otherwise the last permit
    /// executes the ticket after releasing its wire guard.
    #[must_use]
    pub fn destroy_on_finish(&self, settlement: Settlement) -> Claim {
        if self.settlement.set(Mutex::new(Some(settlement))).is_err() {
            return Claim::Deferred;
        }
        if self.lifecycle.retire()
            && let Some((_, session)) = self.claim()
        {
            Claim::Claimed(session)
        } else {
            Claim::Deferred
        }
    }

    fn claim(&self) -> Option<(Settlement, Option<PhysicalSession>)> {
        let ticket = self.settlement.get()?;
        if self.claimed.swap(true, Ordering::AcqRel) {
            return None;
        }
        // Release the host ticket immediately, even if old buffered cursors
        // retain this closed connection for an arbitrary length of time.
        let settle = ticket
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()?;
        let wire = self
            .wire
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        Some((settle, wire.and_then(|wire| self.detach(wire).ok())))
    }

    /// Return the authoritative local lifecycle flag without network traffic.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.lifecycle.is_retired()
    }

    /// Register an owned, synchronized statement for its next safe release.
    /// This never performs I/O or retains a Cursor, SQL or host object. On a
    /// real allocation/poisoning failure the physical session is retired, so an
    /// unrecorded server handle cannot survive in a reusable connection.
    #[must_use]
    pub fn defer_statement(&self, id: u32) -> bool {
        if self.is_closed() {
            return true;
        }
        self.push_deferred_statement(id)
    }

    /// Return an unsent statement release to the next safe command boundary.
    /// The caller must have established that the CLOSE was discarded before
    /// any downstream write. An invalid boundary or queue failure retires
    /// this physical session so the statement cannot be left unrecorded.
    #[must_use]
    pub fn requeue_deferred_statement(&self, lease: &CommandLease<'_>, id: u32) -> bool {
        if self.is_closed()
            || !std::ptr::eq(lease.owner.connection, self)
            || lease.has_owned_response()
        {
            self.retire();
            return false;
        }
        self.push_deferred_statement(id)
    }

    fn push_deferred_statement(&self, id: u32) -> bool {
        let Ok(mut statements) = self.statement_releases.lock() else {
            self.retire();
            return false;
        };
        // Recheck under the same lock as handoff. An old Handle dropping
        // after the seal must never post an ID into a later reset generation.
        if self.is_closed() {
            return true;
        }
        if super::cache::enqueue_release(&mut statements.pending, id).is_err() {
            self.retire();
            return false;
        }

        self.releases_pending.store(true, Ordering::Release);
        true
    }

    /// Take one recorded handle only under this same physical connection's
    /// synchronized command boundary. No caller may insert CLOSE into another
    /// response. The empty path avoids acquiring the resource-list mutex.
    ///
    /// # Errors
    /// Rejects a foreign/unread lease or poisoned release storage.
    pub fn take_deferred_statement(
        &self,
        lease: &CommandLease<'_>,
    ) -> Result<Option<u32>, AccessError> {
        if !std::ptr::eq(lease.owner.connection, self) || lease.has_owned_response() {
            return Err(AccessError::Busy);
        }
        if !self.releases_pending.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut statements = self.statement_releases.lock().map_err(|_| {
            self.retire();
            AccessError::Poisoned
        })?;
        let id = statements.pending.pop();
        if statements.pending.is_empty() {
            // Release the actual allocation once no IDs remain; GC does not
            // turn this thin resource list into retained lifetime history.
            statements.pending = Vec::new();
            self.releases_pending.store(false, Ordering::Release);
        }
        Ok(id)
    }

    /// Copy the last completely confirmed auxiliary reference, even after
    /// close or current-fact invalidation. It grants no command authority.
    ///
    /// # Errors
    /// Returns a native diagnostic-cache poisoning failure.
    pub fn auxiliary_reference(&self) -> Result<Option<ExecutionContext>, AccessError> {
        self.reference
            .lock()
            .map(|reference| *reference)
            .map_err(|_| {
                self.retire();
                AccessError::Poisoned
            })
    }

    /// Save a complete context derived from confirmed facts under command
    /// ownership. Missing current facts must not call this with a guessed value.
    ///
    /// # Errors
    /// Returns a real protected-state poisoning failure; no guessed context is
    /// published. Callers must never use this reference to repair live facts.
    pub fn remember_context(&self, context: ExecutionContext) -> Result<(), AccessError> {
        *self.reference.lock().map_err(|_| {
            self.retire();
            AccessError::Poisoned
        })? = Some(context);
        Ok(())
    }

    /// Acquire the server-command owner immediately; never queue or wait.
    ///
    /// # Errors
    /// Returns Busy for a true overlapping command, Closed after invalidation,
    /// or Poisoned after disabling native state following an unexpected panic.
    pub fn try_command(&self) -> Result<CommandLease<'_>, AccessError> {
        self.try_lease(None, false)
    }

    /// Acquire only an immediately available close boundary. An idle persistent
    /// response owner may be retired without draining; an actual overlapping
    /// I/O lease still returns Busy. Inspect `has_owned_response` before I/O.
    ///
    /// # Errors
    /// Returns the same closed, poisoned or immediate-overlap failures.
    pub fn try_close_command(&self) -> Result<CommandLease<'_>, AccessError> {
        self.try_lease(None, true)
    }

    /// Retain an already acquired command at its real streaming send handoff,
    /// without releasing/reacquiring the wire or retiring on local preflight.
    ///
    /// # Errors
    /// Rejects a foreign connection lease or an existing response owner.
    pub fn retain_command(
        self: &Arc<Self>,
        lease: &mut CommandLease<'_>,
    ) -> Result<OwnedCommand, AccessError> {
        if !std::ptr::eq(lease.owner.connection, self.as_ref()) {
            return Err(AccessError::Busy);
        }
        if lease.live()?.owner.is_some() {
            return Err(AccessError::Busy);
        }
        let key = Arc::new(());
        lease.live()?.owner = Some(Arc::clone(&key));
        Ok(OwnedCommand {
            connection: Arc::clone(self),
            key,
            response_pending: true,
            active: AtomicBool::new(true),
        })
    }

    /// Check whether a new command could start without reserving the connection.
    /// The caller must still acquire a lease before accessing the transport.
    ///
    /// # Errors
    /// Reports an active command, a closed connection or a poisoned wire.
    pub fn observe_command(&self) -> Result<(), AccessError> {
        let observation = self.observe_wire()?;
        // An owned lease can move the wire out between the first check and
        // try_lock. Its permit remains active until the wire is restored.
        if self.lifecycle.is_active() {
            return Err(AccessError::Busy);
        }
        if self.is_closed() {
            return Err(AccessError::Closed);
        }
        match observation.wire.as_ref() {
            None => Err(AccessError::Closed),
            Some(wire) if wire.owner.is_some() => Err(AccessError::Busy),
            Some(_) => Ok(()),
        }
    }

    fn observe_wire(&self) -> Result<WireObservation<'_>, AccessError> {
        if self.lifecycle.is_active() {
            return Err(AccessError::Busy);
        }
        if self.is_closed() {
            return Err(AccessError::Closed);
        }
        match self.wire.try_lock() {
            Ok(wire) => Ok(WireObservation {
                wire,
                _cleanup: ObservationExit(self),
            }),
            Err(TryLockError::WouldBlock) => Err(AccessError::Busy),
            Err(TryLockError::Poisoned(error)) => {
                drop(error);
                self.retire();
                Err(AccessError::Poisoned)
            }
        }
    }

    /// Irreversibly retire without waiting or performing network cleanup.
    /// An in-flight lease releases its transport at its next safe exit.
    pub fn retire(&self) {
        if self.lifecycle.retire() {
            self.release_wire();
        }
    }

    fn release_wire(&self) {
        match self.wire.try_lock() {
            Ok(mut wire) => {
                wire.take();
            }
            Err(TryLockError::Poisoned(error)) => {
                error.into_inner().take();
                self.wire.clear_poison();
            }
            Err(TryLockError::WouldBlock) => (),
        }
    }

    fn try_lease(
        &self,
        owner: Option<&Arc<()>>,
        closing: bool,
    ) -> Result<CommandLease<'_>, AccessError> {
        if self.is_closed() {
            return Err(AccessError::Closed);
        }
        if !self.lifecycle.try_begin() {
            return Err(AccessError::Busy);
        }
        let permit = WirePermit { connection: self };
        if self.is_closed() {
            return Err(AccessError::Closed);
        }
        let wire = match self.wire.try_lock() {
            Ok(wire) => wire,
            Err(TryLockError::WouldBlock) => return Err(AccessError::Busy),
            Err(TryLockError::Poisoned(error)) => {
                error.into_inner().take();
                self.retire();
                self.wire.clear_poison();
                return Err(AccessError::Poisoned);
            }
        };
        if self.is_closed() || wire.is_none() {
            return Err(AccessError::Closed);
        }
        let actual = wire.as_ref().and_then(|session| session.owner.as_ref());
        let matches = match (owner, actual) {
            (None, _) if closing => true,
            (None, None) => true,
            (Some(expected), Some(actual)) => Arc::ptr_eq(expected, actual),
            _ => false,
        };
        if !matches {
            return Err(AccessError::Busy);
        }
        Ok(CommandLease {
            wire,
            owner: permit,
        })
    }
}

/// Native identity for an unfinished command. It owns no Python reference and
/// no lock guard, so a later host call may safely resume it on another thread.
/// Dropping an unfinished owner retires the connection locally, without I/O.
pub struct OwnedCommand {
    connection: Arc<Connection>,
    key: Arc<()>,
    response_pending: bool,
    active: AtomicBool,
}

impl OwnedCommand {
    /// Obtain temporary exclusive protection for this exact response owner.
    ///
    /// # Errors
    /// Returns Busy during a concurrent operation, or Closed after completion
    /// or connection retirement. No operation waits for another host call.
    pub fn resume(&self) -> Result<CommandLease<'_>, AccessError> {
        if !self.active.load(Ordering::Acquire) {
            return Err(AccessError::Closed);
        }
        self.connection.try_lease(Some(&self.key), false)
    }
}

impl Drop for OwnedCommand {
    fn drop(&mut self) {
        if self.active.load(Ordering::Acquire) {
            self.connection.retire();
        }
    }
}

/// Scoped native execution ownership. Releasing it never performs network I/O.
pub struct CommandLease<'a> {
    wire: MutexGuard<'a, Option<WireSession>>,
    // Fields drop in order. Unlock before publishing the idle lifecycle state.
    owner: WirePermit<'a>,
}

impl CommandLease<'_> {
    /// Seal this checkout permanently and move its physical assets once.
    /// Returns None when an unread response or retirement forbids reuse.
    /// # Errors
    /// Preserves transport, lock and snapshot failures.
    pub fn take_physical(mut self) -> Result<Option<PhysicalSession>, WireError> {
        let connection = self.owner.connection;
        let unavailable = connection.is_closed() || self.has_owned_response();
        self.begin_close();
        let wire = self
            .wire
            .take()
            .ok_or(WireError::Malformed("missing physical transport"))?;
        if unavailable || wire.unobserved || connection.settlement.get().is_some() {
            return Ok(None);
        }
        connection.detach(wire).map(Some)
    }

    /// Whether closing must retire an unread response without COM_QUIT or
    /// further reads. Call only while this exclusive close lease is held.
    #[must_use]
    pub fn has_owned_response(&self) -> bool {
        self.wire
            .as_ref()
            .is_some_and(|session| session.owner.is_some())
    }
    /// Release persistent ownership only after the caller has consumed the
    /// command's complete response, including every result and internal tail.
    ///
    /// # Errors
    /// Returns Closed after retirement, or Busy for a different command owner.
    /// This does not infer synchronization from the presence of buffered rows.
    pub fn finish_owned(&mut self, owner: &OwnedCommand) -> Result<(), AccessError> {
        if self.owner.connection.is_closed() {
            return Err(AccessError::Closed);
        }
        let session = self.live()?;
        if !session
            .owner
            .as_ref()
            .is_some_and(|key| Arc::ptr_eq(key, &owner.key))
        {
            return Err(AccessError::Busy);
        }
        session.owner = None;
        owner.active.store(false, Ordering::Release);
        Ok(())
    }

    fn live(&mut self) -> Result<&mut WireSession, AccessError> {
        self.wire.as_mut().ok_or(AccessError::Closed)
    }

    /// Exclusive SQL cache access without exposing the raw channel.
    /// # Errors
    /// Returns Closed after retirement.
    pub fn cache(&mut self) -> Result<&mut super::cache::Cache, AccessError> {
        Ok(&mut self.live()?.cache)
    }
    /// Raw protocol access gives up eligibility for pool handoff. Use
    /// query_io or prepare_io for observable, reusable command exchanges.
    /// # Errors
    /// Returns Closed after invalidation.
    pub fn session(&mut self) -> Result<&mut WireSession, AccessError> {
        let wire = self.live()?;
        wire.unobserved = true;
        Ok(wire)
    }

    /// Read request limits without exposing mutable raw transport.
    /// # Errors
    /// Returns Closed after invalidation.
    pub fn info(&self) -> Result<&WireSession, AccessError> {
        self.wire.as_ref().ok_or(AccessError::Closed)
    }

    /// Borrow the query driver without moving the command guard off thread.
    /// # Errors
    /// Returns Closed after invalidation.
    pub fn query_io(&mut self) -> Result<QueryIo<'_>, AccessError> {
        let connection = self.owner.connection;
        let wire = self.live()?;
        Ok(QueryIo {
            connection,
            channel: &mut wire.channel,
            cache: &mut wire.cache,
        })
    }

    /// Advance a native buffered command and publish every response boundary.
    /// # Errors
    /// Rejects lost ownership, malformed state and protocol failures.
    pub fn advance_query(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Response>, QueryError> {
        let connection = self.owner.connection;
        let mut io = self
            .query_io()
            .map_err(|_| WireError::Malformed("closed query session"))?;
        let step = io.advance(job, budget, Query::advance)?;
        if let ControlStep::Ready(response) = &step {
            connection.lock_facts()?.apply(response.completion())?;
        }
        Ok(step)
    }

    /// Borrow a PREPARE driver that registers the acknowledged ID before
    /// yielding a usable handle to the host.
    /// # Errors
    /// Returns Closed after invalidation.
    pub fn prepare_io(&mut self) -> Result<PrepareIo<'_>, AccessError> {
        let connection = self.owner.connection;
        let wire = self.live()?;
        Ok(PrepareIo {
            connection,
            channel: &mut wire.channel,
            cache: &mut wire.cache,
        })
    }

    /// Send an explicit handle release. Remove ownership only after flush.
    /// # Errors
    /// Returns Closed after invalidation.
    pub fn statement_close_io(&mut self) -> Result<StatementCloseIo<'_>, AccessError> {
        let wire = self.live()?;
        Ok(StatementCloseIo {
            cache: &mut wire.cache,
            channel: &mut wire.channel,
        })
    }

    /// Begin irreversible local close while retaining the transport long enough
    /// for a separately bounded, explicit COM_QUIT attempt.
    pub fn begin_close(&self) {
        self.owner.connection.retire();
    }

    /// Disable and release the owned transport after protocol loss or close.
    /// Immutable metadata and confirmed local facts remain separately owned.
    pub fn invalidate(&mut self) {
        self.begin_close();
        self.wire.take();
    }
}

/// Transferable borrow shared by buffered, managed and streaming sends.
pub struct QueryIo<'a> {
    cache: &'a mut super::cache::Cache,
    connection: &'a Connection,
    channel: &'a mut Channel,
}
impl QueryIo<'_> {
    /// Observe before the first send, including multi-result and stream jobs.
    /// # Errors
    /// Preserves the underlying command failure or invalidated owner.
    pub fn advance<T>(
        &mut self,
        job: &mut Query,
        budget: &mut IoBudget,
        advance: impl FnOnce(
            &mut Query,
            &mut Channel,
            &mut IoBudget,
        ) -> Result<ControlStep<T>, QueryError>,
    ) -> Result<ControlStep<T>, QueryError> {
        if job.starting() {
            let mut facts = self.connection.lock_facts()?;
            if let Some(id) = job.statement_id() {
                let active = self.cache.active();
                job.execution = self.cache.execution().filter(|execution| execution.1 == id);
                job.observe(&mut facts, active.as_slice());
            } else if matches!(job.observe(&mut facts, &[]), ControlStep::Control) {
                return Ok(ControlStep::Control);
            }
        }
        let result = advance(job, self.channel, budget);
        if let Err(QueryError::Result(crate::result::text::ResultError::Server(server))) = &result
            && matches!(server.error_code(), 1243 | 1615)
            && let Some(execution) = job.execution
        {
            self.cache.invalidate(execution);
        }
        result
    }
}

/// Transferable PREPARE exchange under a live lease.
pub struct PrepareIo<'a> {
    cache: &'a mut super::cache::Cache,
    connection: &'a Connection,
    channel: &'a mut Channel,
}
impl PrepareIo<'_> {
    /// Bind the SQL classification to the server ID until release or handoff.
    /// # Errors
    /// Failure after acknowledgement requires retiring the session.
    pub fn advance(
        &mut self,
        job: &mut Prepare,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Statement>, QueryError> {
        {
            let facts = self.connection.lock_facts()?;
            if matches!(job.observe(&facts), ControlStep::Control) {
                return Ok(ControlStep::Control);
            }
        }
        self.advance_observed(job, budget)
    }

    fn advance_observed(
        &mut self,
        job: &mut Prepare,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Statement>, QueryError> {
        let step = job.advance(self.channel, budget)?;
        if let ControlStep::Ready(statement) = &step {
            self.cache.prepared(statement.id, job.mutates_session());
        }
        Ok(step)
    }
}

/// Transferable COM_STMT_CLOSE exchange.
pub struct StatementCloseIo<'a> {
    cache: &'a mut super::cache::Cache,
    channel: &'a mut Channel,
}
impl StatementCloseIo<'_> {
    /// Release only the acknowledged handle belonging to the current checkout.
    /// # Errors
    /// Preserves protocol and ownership failures.
    pub fn advance(
        &mut self,
        job: &mut crate::protocol::prepared::Close,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<()>, QueryError> {
        let step = job.advance(self.channel, budget)?;
        if matches!(step, ControlStep::Ready(())) {
            self.cache.closed(job.id());
        }
        Ok(step)
    }
}

struct WireObservation<'a> {
    // Field order ensures cleanup can reacquire the wire even on early exit.
    wire: MutexGuard<'a, Option<WireSession>>,
    _cleanup: ObservationExit<'a>,
}

struct ObservationExit<'a>(&'a Connection);

impl Drop for ObservationExit<'_> {
    fn drop(&mut self) {
        let connection = self.0;
        // A concurrent retire may have missed the short guard. Active permits
        // and pool settlement tickets retain their own exclusive handoff.
        if connection.is_closed()
            && !connection.lifecycle.is_active()
            && connection.settlement.get().is_none()
        {
            connection.release_wire();
        }
    }
}

struct WirePermit<'a> {
    connection: &'a Connection,
}

impl Drop for WirePermit<'_> {
    fn drop(&mut self) {
        if self.connection.lifecycle.finish() {
            if self.connection.settlement.get().is_none() {
                self.connection.release_wire();
            } else if let Some((settle, session)) = self.connection.claim() {
                settle(session);
            }
        }
    }
}

/// A close failure. The transport is retired even when the notification fails.
#[derive(Debug, thiserror::Error)]
pub enum CloseError {
    /// This command lease no longer owns a live transport.
    #[error(transparent)]
    Access(#[from] AccessError),
    /// The quit packet could not be prepared.
    #[error(transparent)]
    Wire(#[from] WireError),
    /// Sending or flushing the quit notification failed.
    #[error(transparent)]
    Channel(#[from] ChannelError),
}

/// An explicit COM_QUIT send under the caller's existing close budget.
/// No response is expected. Dropping an interrupted job only releases locally;
/// it never grants a fresh network deadline or retries the notification.
pub struct Close<'a> {
    lease: CommandLease<'a>,
    sender: MessageWriter,
    finished: bool,
}

impl<'a> Close<'a> {
    /// Irreversibly enter the closing phase after acquiring command ownership.
    ///
    /// # Errors
    /// Returns unavailable transport or an invalid send-limit failure. Local
    /// retirement still takes place on every preparation failure.
    pub fn new(mut lease: CommandLease<'a>) -> Result<Self, CloseError> {
        lease.begin_close();
        let prepared = (|| -> Result<_, CloseError> {
            let session = lease.session()?;
            session.channel.new_command()?;
            Ok(MessageWriter::new(1, session.max_send)?)
        })();
        let sender = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                lease.invalidate();
                return Err(error);
            }
        };
        Ok(Self {
            lease,
            sender,
            finished: false,
        })
    }

    /// Send and flush the notification, yielding only for host signal checks.
    /// The budget uses write/operation timeouts; no read is performed.
    ///
    /// # Errors
    /// Preserves the actual send, timeout or lifecycle failure after releasing
    /// the transport. A failed close can never make this connection reusable.
    pub fn advance(&mut self, budget: &mut IoBudget) -> Result<ControlStep<()>, CloseError> {
        let result = self.io().and_then(|mut io| io.advance(budget));
        if result.is_err() || matches!(result, Ok(ControlStep::Ready(()))) {
            self.lease.invalidate();
            self.finished = true;
        }
        result
    }

    /// Borrow only native transfer fields for an off-GIL IO segment. The
    /// command lease and its non-Send mutex guard remain on the caller thread.
    /// Dropping this borrow does not release the enclosing retirement owner.
    ///
    /// # Errors
    /// Returns Closed after completion or retirement of the actual transport.
    pub fn io(&mut self) -> Result<CloseIo<'_>, CloseError> {
        if self.finished {
            return Err(AccessError::Closed.into());
        }
        Ok(CloseIo {
            channel: &mut self.lease.session()?.channel,
            sender: &mut self.sender,
        })
    }
}

/// Transferable close IO with no mutex guard or host object. The enclosing
/// Close retains the actual command and always retires the transport on drop.
pub struct CloseIo<'a> {
    channel: &'a mut Channel,
    sender: &'a mut MessageWriter,
}

impl CloseIo<'_> {
    /// Advance the shared COM_QUIT without a response or fresh timeout budget.
    ///
    /// # Errors
    /// Returns the original transport, framing or deadline failure.
    pub fn advance(&mut self, budget: &mut IoBudget) -> Result<ControlStep<()>, CloseError> {
        Ok(self
            .channel
            .send_control_until_control(self.sender, &[1], budget)?)
    }
}

impl Drop for Close<'_> {
    fn drop(&mut self) {
        self.lease.invalidate();
    }
}

#[cfg(test)]
pub(crate) use tests::connection_with_channel;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Scope;
    use crate::protocol::auth::AuthPath;
    use crate::session::initialize::Confirmed;
    use crate::transport::socket::Transport;
    use mysql_common::constants::StatusFlags;
    use std::net::TcpListener;
    use std::sync::Arc;

    #[test]
    fn deferred_statement_ids_are_local_and_require_a_safe_matching_boundary() {
        let connection = connection();
        let other = self::connection();
        assert!(connection.defer_statement(17));
        assert!(connection.defer_statement(29));
        let foreign = other.try_command().unwrap();
        assert_eq!(
            connection.take_deferred_statement(&foreign),
            Err(AccessError::Busy)
        );
        let owner = connection
            .retain_command(&mut connection.try_command().unwrap())
            .unwrap();
        let owned = owner.resume().unwrap();
        assert_eq!(
            connection.take_deferred_statement(&owned),
            Err(AccessError::Busy)
        );
        drop(owned);
        let mut owned = owner.resume().unwrap();
        owned.finish_owned(&owner).unwrap();
        assert_eq!(connection.take_deferred_statement(&owned), Ok(Some(29)));
        assert_eq!(connection.take_deferred_statement(&owned), Ok(Some(17)));
        assert_eq!(connection.take_deferred_statement(&owned), Ok(None));
        assert_eq!(
            connection
                .statement_releases
                .lock()
                .unwrap()
                .pending
                .capacity(),
            0
        );
        assert!(!connection.releases_pending.load(Ordering::Acquire));
        drop(owned);
        assert!(!connection.is_closed());
    }

    #[test]
    fn deferred_statement_requeue_retires_on_foreign_or_unread_lease() {
        let first = connection();
        let other = connection();
        let foreign = other.try_command().unwrap();
        assert!(!first.requeue_deferred_statement(&foreign, 17));
        assert!(first.is_closed());
        assert!(!other.is_closed());
        assert!(first.statement_releases.lock().unwrap().pending.is_empty());

        drop(foreign);
        let owner = other
            .retain_command(&mut other.try_command().unwrap())
            .unwrap();
        let unread = owner.resume().unwrap();
        assert!(!other.requeue_deferred_statement(&unread, 29));
        assert!(other.is_closed());
        assert!(other.statement_releases.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn poisoned_handoff_and_reference_retire_the_session() {
        let first = connection();
        let lease = first.try_close_command().unwrap();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _facts = first.facts.lock().unwrap();
            panic!("poison facts");
        }));
        assert!(panic.is_err());
        assert!(matches!(lease.take_physical(), Err(WireError::Poisoned)));
        assert!(first.is_closed());

        let second = connection();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _reference = second.reference.lock().unwrap();
            panic!("poison reference");
        }));
        assert!(panic.is_err());
        assert!(matches!(
            second.auxiliary_reference(),
            Err(AccessError::Poisoned)
        ));
        assert!(second.is_closed());
        assert!(matches!(second.try_command(), Err(AccessError::Closed)));
    }

    #[test]
    fn closed_statement_registration_needs_no_retained_resource_record() {
        let connection = connection();
        connection.retire();
        assert!(connection.defer_statement(9));
        assert!(
            connection
                .statement_releases
                .lock()
                .unwrap()
                .pending
                .is_empty()
        );
    }

    #[test]
    fn idle_unread_close_owns_the_actual_boundary_without_draining() {
        let connection = connection();
        let response = connection
            .retain_command(&mut connection.try_command().unwrap())
            .unwrap();
        let mut close = connection.try_close_command().unwrap();
        assert!(close.has_owned_response());
        close.invalidate();
        drop(close);
        assert!(connection.is_closed());
        assert!(matches!(response.resume(), Err(AccessError::Closed)));
    }

    #[test]
    fn actual_response_operation_keeps_close_immediately_busy() {
        let connection = connection();
        let response = connection
            .retain_command(&mut connection.try_command().unwrap())
            .unwrap();
        let mut active = response.resume().unwrap();
        assert!(matches!(
            connection.try_close_command(),
            Err(AccessError::Busy)
        ));
        active.finish_owned(&response).unwrap();
        drop(active);
        let close = connection.try_close_command().unwrap();
        assert!(!close.has_owned_response());
        drop(close);
        assert!(!connection.is_closed());
    }

    #[test]
    fn persistent_handoff_rejects_a_foreign_connection_lease() {
        let first = connection();
        let second = connection();
        let mut lease = first.try_command().unwrap();
        assert!(matches!(
            second.retain_command(&mut lease),
            Err(AccessError::Busy)
        ));
        assert!(!lease.has_owned_response());
        let response = first.retain_command(&mut lease).unwrap();
        lease.finish_owned(&response).unwrap();
    }

    fn connection() -> Arc<Connection> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let channel = Channel::new(
            Transport::tcp(listener.local_addr().unwrap()).unwrap(),
            false,
        );
        connection_with_channel(channel)
    }

    pub(crate) fn connection_with_channel(channel: Channel) -> Arc<Connection> {
        Arc::new(Connection {
            wire: Mutex::new(Some(WireSession {
                cache: Default::default(),
                channel,
                capabilities: CapabilityFlags::empty(),
                max_send: 1024,
                max_receive: 1024,
                owner: None,
                unobserved: false,
            })),
            lifecycle: Lifecycle::default(),
            timing: Timing::new(std::time::Instant::now(), None, 0),
            settlement: OnceLock::new(),
            claimed: AtomicBool::new(false),
            metadata: Arc::new(ServerMetadata {
                version: "8.4.0".into(),
                version_tuple: (8, 4, 0),
                connection_id: 1,
                status: StatusFlags::empty(),
                auth_path: AuthPath::Fast,
            }),
            reference: Mutex::new(None),
            statement_releases: Mutex::default(),
            releases_pending: AtomicBool::new(false),
            facts: Mutex::new(
                Confirmed {
                    status: StatusFlags::empty(),
                    database: None,
                    time_zone: "+00:00".into(),
                    sql_mode: String::new(),
                    encoding: crate::charset::resolve(None, None).unwrap(),
                    server_timeouts: [1; 4],
                    server_packet_limit: 1024,
                }
                .into(),
            ),
            result_pool: crate::memory::Pool::new(4096),
        })
    }

    #[test]
    fn persistent_owner_blocks_commands_between_calls_and_moves_across_threads() {
        let connection = connection();
        let owner = connection
            .retain_command(&mut connection.try_command().unwrap())
            .unwrap();
        assert!(matches!(connection.try_command(), Err(AccessError::Busy)));
        {
            let _lease = owner.resume().unwrap();
            assert!(matches!(owner.resume(), Err(AccessError::Busy)));
        }
        assert!(matches!(connection.try_command(), Err(AccessError::Busy)));
        std::thread::scope(|threads| {
            threads
                .spawn(|| {
                    assert_eq!(
                        connection.facts.lock().unwrap().time_zone.as_deref(),
                        Some("+00:00")
                    );
                    let mut lease = owner.resume().unwrap();
                    lease.finish_owned(&owner).unwrap();
                })
                .join()
                .unwrap();
        });
        assert!(matches!(owner.resume(), Err(AccessError::Closed)));
        assert!(connection.try_command().is_ok());
        drop(owner);
        assert!(
            !connection.is_closed(),
            "a completed owner must not retire the wire"
        );
    }

    #[test]
    fn lost_reader_retires_without_network_and_inflight_lease_releases_wire() {
        let connection = connection();
        let owner = connection
            .retain_command(&mut connection.try_command().unwrap())
            .unwrap();
        drop(owner);
        assert!(connection.is_closed());
        assert!(connection.wire.lock().unwrap().is_none());

        let connection = self::connection();
        let owner = connection
            .retain_command(&mut connection.try_command().unwrap())
            .unwrap();
        let lease = owner.resume().unwrap();
        // A concurrent Connection.close cannot wait for the live operation or
        // send another command over its incomplete response.
        connection.retire();
        assert!(connection.is_closed());
        drop(lease);
        assert!(connection.wire.lock().unwrap().is_none());
        drop(owner);
    }

    #[test]
    fn retirement_claim_crosses_the_wire_unlock_on_lease_exit() {
        for retire_before_unlock in [false, true] {
            let connection = connection();
            let CommandLease { wire, owner } = connection.try_command().unwrap();
            let wire = if retire_before_unlock {
                Some(wire)
            } else {
                drop(wire);
                None
            };
            std::thread::scope(|threads| {
                threads.spawn(|| connection.retire()).join().unwrap();
            });
            assert!(matches!(connection.try_command(), Err(AccessError::Closed)));
            if let Some(wire) = wire {
                assert!(wire.is_some());
                drop(wire);
            }
            drop(owner);
            assert!(connection.wire.try_lock().unwrap().is_none());
        }
    }

    #[test]
    fn compressed_control_frames_flush_when_results_own_the_total_quota() {
        use crate::protocol::prepared::Close as StatementClose;
        use crate::transport::compression::Algorithm;
        use std::io::Read;

        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let (connection, mut peer, mut budget) = compressed_connection(algorithm);
            let scope = Scope::new(Arc::clone(&connection.result_pool), 4096).unwrap();
            let _credit = scope.charge(4096 - scope.used()).unwrap();
            let mut lease = connection.try_command().unwrap();
            // Identical bytes on the ordinary path must still respect quota.
            let channel = &mut lease.session().unwrap().channel;
            for payload in [&[1][..], &[0x19, 42, 0, 0, 0]] {
                channel.new_command().unwrap();
                let mut writer = MessageWriter::new(payload.len(), 1024).unwrap();
                assert!(matches!(
                    channel.send_until_control(&mut writer, payload, &mut budget, Some(&scope)),
                    Err(ChannelError::Wire(WireError::Memory(_)))
                ));
                assert!(channel.discarded_unsent_command());
                assert_eq!(connection.result_pool.used(), 4096);
            }
            let mut statement = StatementClose::new_control(42, 1024).unwrap();
            while !matches!(
                statement
                    .advance(&mut lease.session().unwrap().channel, &mut budget)
                    .unwrap(),
                ControlStep::Ready(())
            ) {}
            assert_eq!(connection.result_pool.used(), 4096);
            assert!(!connection.is_closed());
            let mut close = Close::new(lease).unwrap();
            while !matches!(close.advance(&mut budget).unwrap(), ControlStep::Ready(())) {}
            assert!(connection.is_closed());
            assert_eq!(connection.result_pool.used(), 4096);
            // Both frames are below the compression threshold and have their
            // own sequence zero and exact payload, with no server response.
            let mut wire = [0; 28];
            peer.read_exact(&mut wire).unwrap();
            assert_eq!(
                wire,
                [
                    9, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0x19, 42, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 1, 0,
                    0, 0, 0x01,
                ]
            );
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn discarded_statement_close_requeues_once_but_partial_write_cannot_be_requeued() {
        use crate::memory::{MemoryError, NEXT_CONTROL_FRAME_LIMIT};
        use crate::protocol::prepared::Close as StatementClose;
        use crate::session::query::QueryError;
        use crate::transport::compression::{Algorithm, FAIL_NEXT_COMPRESSED_BODY_WRITE};
        use std::io::Read;

        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let (connection, mut peer, mut budget) = compressed_connection(algorithm);
            assert!(connection.defer_statement(17));
            assert!(connection.defer_statement(42));
            let mut lease = connection.try_command().unwrap();
            assert_eq!(connection.take_deferred_statement(&lease), Ok(Some(42)));
            let mut close = StatementClose::new_control(42, 1024).unwrap();
            NEXT_CONTROL_FRAME_LIMIT.set(Some(8));
            assert!(matches!(
                close.advance(&mut lease.session().unwrap().channel, &mut budget),
                Err(QueryError::Channel(ChannelError::Wire(WireError::Memory(
                    MemoryError::Result {
                        required: 9,
                        limit: 8
                    }
                ))))
            ));
            assert!(close.discarded_unsent_command());
            assert!(!close.has_started());
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            peer.set_nonblocking(false).unwrap();
            assert!(connection.requeue_deferred_statement(&lease, 42));
            drop(lease);
            let mut lease = connection.try_command().unwrap();
            assert_eq!(connection.take_deferred_statement(&lease), Ok(Some(42)));
            let mut close = StatementClose::new_control(42, 1024).unwrap();
            while !matches!(
                close
                    .advance(&mut lease.session().unwrap().channel, &mut budget)
                    .unwrap(),
                ControlStep::Ready(())
            ) {}
            let mut wire = [0; 16];
            peer.read_exact(&mut wire).unwrap();
            assert_eq!(wire, [9, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0x19, 42, 0, 0, 0]);
            assert_eq!(connection.take_deferred_statement(&lease), Ok(Some(17)));
            assert_eq!(connection.take_deferred_statement(&lease), Ok(None));

            let mut close = StatementClose::new_control(17, 1024).unwrap();
            FAIL_NEXT_COMPRESSED_BODY_WRITE.set(true);
            assert!(matches!(
                close.advance(&mut lease.session().unwrap().channel, &mut budget),
                Err(QueryError::Channel(ChannelError::Wire(WireError::Io(error))))
                    if error.kind() == std::io::ErrorKind::BrokenPipe
            ));
            assert!(close.has_started());
            assert!(!close.discarded_unsent_command());
            assert!(lease.session().unwrap().channel.new_command().is_err());
            lease.invalidate();
            let mut header = [0; 7];
            peer.read_exact(&mut header).unwrap();
            assert_eq!(header, [9, 0, 0, 0, 0, 0, 0]);
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    fn compressed_connection(
        algorithm: crate::transport::compression::Algorithm,
    ) -> (Arc<Connection>, std::net::TcpStream, IoBudget) {
        use crate::transport::deadline::{Direction, TimeoutKind};
        use std::time::Duration;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut channel = Channel::new(
            Transport::tcp(listener.local_addr().unwrap()).unwrap(),
            false,
        );
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut budget = IoBudget::new(
            TimeoutKind::Operation,
            Some(Duration::from_secs(2)),
            None,
            None,
        );
        while !channel.connected().unwrap() {
            channel.wait(Direction::Write, &mut budget).unwrap();
        }
        channel.enable_compression(algorithm, 3).unwrap();
        (connection_with_channel(channel), peer, budget)
    }

    #[test]
    fn vector_support_follows_the_handshake_in_live_and_saved_contexts() {
        use crate::session::connect::Authenticated;
        use crate::transport::deadline::TimeoutKind;
        for (version_tuple, supported) in [
            ((8, 4, 0), false),
            ((9, 6, 99), false),
            ((9, 7, 0), true),
            ((10, 0, 0), true),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let channel = Channel::new(
                Transport::tcp(listener.local_addr().unwrap()).unwrap(),
                false,
            );
            let connection = Connection::new(Ready {
                cache: Default::default(),
                delivery: None,
                transport: Authenticated {
                    channel,
                    capabilities: CapabilityFlags::empty(),
                    metadata: ServerMetadata {
                        version: "unused".into(),
                        version_tuple,
                        connection_id: 1,
                        status: StatusFlags::empty(),
                        auth_path: AuthPath::Fast,
                    },
                    budget: IoBudget::new(TimeoutKind::Connect, None, None, None),
                    max_send: 1024,
                    max_receive: 1024,
                },
                confirmed: Confirmed {
                    status: StatusFlags::empty(),
                    database: None,
                    time_zone: "+00:00".into(),
                    sql_mode: String::new(),
                    encoding: crate::charset::resolve(None, None).unwrap(),
                    server_timeouts: [1; 4],
                    server_packet_limit: 1024,
                },
            });
            let mut facts = connection.facts.lock().unwrap();
            assert_eq!(
                facts
                    .execution_context(1024)
                    .unwrap()
                    .binding
                    .vector_supported,
                supported
            );
            facts.invalidate_unconfirmed();
            assert_eq!(
                connection
                    .auxiliary_reference()
                    .unwrap()
                    .unwrap()
                    .binding
                    .vector_supported,
                supported
            );
        }
    }

    #[test]
    fn auxiliary_reference_is_independent_of_invalid_live_facts_and_close() {
        let connection = connection();
        let original = connection
            .facts
            .lock()
            .unwrap()
            .execution_context(1024)
            .unwrap();
        connection.remember_context(original).unwrap();
        assert!(original.binding.utc_confirmed);
        connection.facts.lock().unwrap().invalidate_unconfirmed();
        assert!(
            connection
                .facts
                .lock()
                .unwrap()
                .execution_context(1024)
                .is_err()
        );
        connection.retire();
        let saved = connection.auxiliary_reference().unwrap().unwrap();
        assert_eq!(saved.binding.codec.name(), original.binding.codec.name());
        assert_eq!(saved.binding.limit, 1024);
        assert!(saved.binding.utc_confirmed);
        assert!(
            connection.facts.lock().unwrap().needs_context(),
            "reading the reference must not restore authority"
        );
    }
    #[test]
    fn physical_handoff_preserves_closed_diagnostics_and_moves_pending_releases() {
        use crate::transport::compression::Algorithm;
        use std::io::Read;
        let (old, mut peer, _) = compressed_connection(Algorithm::Zlib);
        assert!(old.defer_statement(73));
        old.try_command()
            .unwrap()
            .cache()
            .unwrap()
            .prepared(74, false);
        let session = old
            .try_close_command()
            .unwrap()
            .take_physical()
            .unwrap()
            .unwrap();
        assert!(matches!(old.try_command(), Err(AccessError::Closed)));
        assert!(old.wire.lock().unwrap().is_none());
        let fresh = Connection::from_physical(session, 4096);
        assert!(!Arc::ptr_eq(&fresh.result_pool, &old.result_pool));
        assert!(Arc::ptr_eq(&fresh.metadata, &old.metadata));
        fresh.facts.lock().unwrap().time_zone = None;
        assert_eq!(
            old.facts.lock().unwrap().time_zone.as_deref(),
            Some("+00:00")
        );
        assert_eq!(
            fresh.take_deferred_statement(&fresh.try_command().unwrap()),
            Ok(Some(74))
        );
        assert_eq!(
            fresh.take_deferred_statement(&fresh.try_command().unwrap()),
            Ok(Some(73))
        );
        fresh.retire();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn marker_and_permit_settle_exactly_once_after_unlock() {
        use std::sync::{Barrier, atomic::AtomicUsize};
        for order in 0..34 {
            let owner = connection();
            let active = owner.try_command().unwrap();
            let count = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&count);
            let weak = Arc::downgrade(&owner);
            let settle: Settlement = Arc::new(move |physical| {
                assert!(physical.is_some());
                assert!(weak.upgrade().unwrap().wire.try_lock().unwrap().is_none());
                observed.fetch_add(1, Ordering::SeqCst);
            });
            let mark = || {
                if let Claim::Claimed(physical) = owner.destroy_on_finish(Arc::clone(&settle)) {
                    settle(physical)
                }
            };
            match order {
                0 => {
                    mark();
                    assert_eq!(count.load(Ordering::SeqCst), 0);
                    drop(active)
                }
                1 => {
                    drop(active);
                    mark()
                }
                _ => {
                    let start = Barrier::new(2);
                    std::thread::scope(|threads| {
                        threads.spawn(|| {
                            start.wait();
                            mark()
                        });
                        start.wait();
                        drop(active);
                    });
                }
            }
            mark();
            assert_eq!(count.load(Ordering::SeqCst), 1);
            assert!(matches!(owner.try_command(), Err(AccessError::Closed)));
        }
    }

    #[test]
    fn physical_controls_send_exact_bytes_and_reject_server_error() {
        use super::super::initialize::{Options, PoolCommand, SessionSetup};
        use crate::protocol::framing::{Sequence, read_message, write_message};
        use crate::transport::deadline::{Direction, TimeoutKind};
        use std::time::Duration;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut channel = Channel::new(
            Transport::tcp(listener.local_addr().unwrap()).unwrap(),
            false,
        );
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut budget = IoBudget::new(
            TimeoutKind::PoolAcquire,
            Some(Duration::from_secs(3)),
            None,
            None,
        );
        while !channel.connected().unwrap() {
            channel.wait(Direction::Write, &mut budget).unwrap();
        }
        let owner = connection_with_channel(channel);
        let mut physical = owner
            .try_close_command()
            .unwrap()
            .take_physical()
            .unwrap()
            .unwrap()
            .value;
        physical.wire.capabilities = CapabilityFlags::CLIENT_PROTOCOL_41;
        let server = std::thread::spawn(move || {
            for request in [
                &b"\x0e"[..],
                b"\x1f",
                "\x02数据库".as_bytes(),
                b"\x1b\x01\x00",
            ] {
                let mut seq = Sequence::default();
                assert_eq!(
                    read_message(&mut peer, &mut seq, 4096).unwrap().as_slice(),
                    request
                );
                let response: &[u8] = if request[0] == 0x1b {
                    b"\xff\x28\x04#42000denied"
                } else {
                    b"\0\0\0\x02\0\0\0"
                };
                write_message(&mut peer, response, &mut seq, 4096).unwrap();
            }
        });
        let mut ping = PoolCommand::ping(&physical.wire, 65536).unwrap();
        while matches!(
            ping.advance(&mut physical, &mut budget).unwrap(),
            ControlStep::Control
        ) {}
        let options = Options {
            encoding: crate::charset::resolve(None, None).unwrap(),
            autocommit: true,
            sql_mode: None,
            server_timeouts: [None, None, None, None],
            result_memory_limit: 65536,
        };
        let mut reset =
            SessionSetup::reset(physical, options, Some("数据库".as_bytes()), budget).unwrap();
        loop {
            match reset.advance() {
                Ok(ControlStep::Control) => (),
                Ok(ControlStep::Ready(_)) => panic!("accepted failed option restore"),
                Err(error) => {
                    assert!(error.to_string().contains("denied"), "{error}");
                    break;
                }
            }
        }
        server.join().unwrap();
    }
}

mod owned;
pub use owned::{OperationSettlement, OwnedLease, SharedOperationSlot};
