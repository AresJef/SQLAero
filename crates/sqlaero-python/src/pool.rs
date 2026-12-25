#![deny(unsafe_code)]
//! Blocking host for the native pool state machine.
use crate::{
    config::{self, Argument},
    connect_options::ConnectOptions,
    connection::{self, Connection, ControlAttempt, OpError},
    errors,
    transaction::Transaction,
};
use pyo3::{
    exceptions::{PyResourceWarning, PyTypeError, PyValueError},
    prelude::*,
    types::PyInt,
};
use sqlaero_core::{
    error::ClientErrorCode,
    pool::{
        self, Acquire, Exit, Failure, Grant, Open, PoolConfig, Publication, Return, Slot, State,
        Timing,
    },
    session::{
        initialize::PoolCommand,
        shared::{Claim, Connection as NativeConnection, Physical, PhysicalSession, Settlement},
        state::ReturnPlan,
    },
    transport::{
        channel::ControlStep,
        deadline::{IoBudget, TimeoutKind},
    },
};
use std::{
    process,
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

struct StateLock {
    core: pool::Pool<Physical, Arc<SyncWaitNode>, OpenError>,
    active: Vec<Weak<NativeConnection>>,
    epoch: u64,
}
struct Shared {
    state: Mutex<StateLock>,
    options: Py<ConnectOptions>,
    config: PoolConfig,
}
fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}
fn discard_reason(error: &OpError) -> Return<Physical> {
    match error {
        OpError::Signal(_) => Return::Cancelled,
        OpError::Failure(_) => Return::Discard,
    }
}
pub(crate) fn acquire_deadline(error: &Bound<'_, PyAny>) -> bool {
    let Ok(native) = error.extract::<PyRef<'_, errors::SQLAeroError>>() else {
        return false;
    };
    matches!(
        native.code(),
        Some(crate::py_util::SignedInteger::Small(code))
            if *code == ClientErrorCode::PoolAcquireDeadline as i128
    )
}
pub(crate) fn closed(py: Python<'_>) -> PyErr {
    errors::client(py, ClientErrorCode::PoolState, "Pool is closed")
}
fn warn(message: &std::ffi::CStr) {
    Python::try_attach(|py| {
        let _ = PyErr::warn(py, &py.get_type::<PyResourceWarning>(), message, 1);
    });
}
// Detach inherited owners while holding the pool lock. Closing a descriptor
// or upgrading a weak reference must happen only after releasing that lock.
#[derive(Default)]
struct Inherited {
    resources: Option<pool::Inherited<Physical, Arc<SyncWaitNode>, OpenError>>,
    active: Vec<Weak<NativeConnection>>,
}

impl Drop for Inherited {
    fn drop(&mut self) {
        for old in &self.active {
            if let Some(native) = old.upgrade() {
                native.retire();
            }
        }
    }
}

pub(crate) enum OpenError {
    Saved(Py<errors::SavedFailureOwner>),
    CaptureFailed,
}

impl OpenError {
    pub(crate) fn capture(py: Python<'_>, error: &PyErr) -> Self {
        errors::SavedFailureOwner::capture(py, error).map_or(Self::CaptureFailed, Self::Saved)
    }
    pub(crate) fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::Saved(owner) => Self::Saved(owner.clone_ref(py)),
            Self::CaptureFailed => Self::CaptureFailed,
        }
    }
}

type Transfer = Grant<Physical, OpenError>;
type PoolTurn<'a> = pool::Turn<'a, Physical, Arc<SyncWaitNode>, OpenError>;

#[derive(Default)]
#[expect(
    clippy::large_enum_variant,
    reason = "the node already owns storage for a transfer without allocating during handoff"
)]
enum WaitSlot {
    #[default]
    Waiting,
    Granted(Transfer),
    Abandoned,
}
#[derive(Default)]
struct SyncWaitNode {
    slot: Mutex<WaitSlot>,
    wake: Condvar,
}
// Drop failed open notifications (which may own Python errors) outside both locks.
fn reclaimable(grant: Transfer) -> Option<Transfer> {
    match grant {
        Grant::Candidate(..) | Grant::Connect(_) => Some(grant),
        _ => None,
    }
}
impl SyncWaitNode {
    fn register(target: &mut Option<Arc<Self>>) -> Arc<Self> {
        let node = Arc::new(Self::default());
        *target = Some(node.clone());
        node
    }
    fn send(&self, grant: Transfer) -> Option<Transfer> {
        let mut slot = lock(&self.slot);
        if !matches!(*slot, WaitSlot::Waiting) {
            drop(slot);
            return reclaimable(grant);
        }
        *slot = WaitSlot::Granted(grant);
        drop(slot);
        self.wake.notify_one();
        None
    }
    fn take(&self) -> Option<Transfer> {
        let previous = std::mem::replace(&mut *lock(&self.slot), WaitSlot::Abandoned);
        match previous {
            WaitSlot::Granted(grant) => reclaimable(grant),
            _ => None,
        }
    }
    fn wait(&self, py: Python<'_>, deadline: Option<Instant>) -> Result<Transfer, OpError> {
        let pid = process::id();
        loop {
            // Signal handlers may re-enter the pool or fork. Neither lock may be held.
            py.check_signals().map_err(OpError::Signal)?;
            if process::id() != pid {
                return Err(closed(py).into());
            }
            let slice = sqlaero_core::transport::deadline::CONTROL_INTERVAL;
            let duration = deadline.map_or(slice, |end| {
                slice.min(end.saturating_duration_since(Instant::now()))
            });
            if duration.is_zero() {
                return Err(errors::timeout(py, TimeoutKind::PoolAcquire).into());
            }
            {
                let mut slot = lock(&self.slot);
                if matches!(*slot, WaitSlot::Granted(_))
                    && let WaitSlot::Granted(grant) =
                        std::mem::replace(&mut *slot, WaitSlot::Abandoned)
                {
                    return Ok(grant);
                }
            }
            py.detach(|| {
                let slot = lock(&self.slot);
                if matches!(*slot, WaitSlot::Waiting) {
                    drop(self.wake.wait_timeout(slot, duration));
                }
            });
        }
    }
}

impl Shared {
    fn transition<R>(
        &self,
        action: impl FnOnce(&mut PoolTurn<'_>, &mut Vec<Weak<NativeConnection>>) -> R,
    ) -> R {
        let mut inherited = Inherited::default();
        let (result, mut wake, mut more) = {
            let mut state = lock(&self.state);
            let StateLock {
                core,
                active,
                epoch,
            } = &mut *state;
            let (mut turn, idle) = core.enter(process::id());
            inherited.resources = idle;
            if turn.epoch() != *epoch {
                *epoch = turn.epoch();
                inherited.active = std::mem::take(active);
            }
            let result = action(&mut turn, active);
            if !turn.has_wakeups() {
                return result;
            }
            (result, turn.pop_wakeup(), turn.has_wakeups())
        };
        while let Some(notification) = wake {
            let rejected = notification.waiter.send(notification.grant);
            if rejected.is_none() && !more {
                break;
            }
            let mut state = lock(&self.state);
            let (mut turn, idle) = state.core.enter(process::id());
            let late = rejected.map(|grant| turn.relay_unclaimed(grant, Instant::now()));
            wake = turn.pop_wakeup();
            more = turn.has_wakeups();
            drop(state);
            drop((idle, late));
        }
        result
    }
    fn snapshot(&self) -> (State, pool::PoolStats) {
        self.transition(|turn, _| turn.snapshot())
    }
    fn wait(
        &self,
        py: Python<'_>,
        ticket: pool::Waiter,
        node: Arc<SyncWaitNode>,
        deadline: Option<Instant>,
    ) -> Result<Transfer, OpError> {
        match node.wait(py, deadline) {
            Ok(grant) => {
                let claimed = self.transition(|turn, _| turn.claim(ticket, grant, Instant::now()));
                Ok(claimed.grant)
            }
            Err(error) => {
                let exit = match error {
                    OpError::Signal(_) => Exit::Cancelled,
                    OpError::Failure(_) => Exit::Timeout,
                };
                let rejected = node.take();
                let detached = self.transition(|turn, _| {
                    let now = Instant::now();
                    let removed = turn.leave_queue(ticket, now, exit);
                    let retired = rejected.map(|grant| turn.relay_unclaimed(grant, now));
                    (removed, retired)
                });
                drop(detached);
                Err(error)
            }
        }
    }
    fn settle(
        &self,
        slot: Slot,
        outcome: Return<Physical>,
        native: Option<&Weak<NativeConnection>>,
    ) {
        let mut expired = Vec::new();
        let late = self.transition(|turn, active| {
            if let Some(native) = native {
                active.retain(|v| !v.ptr_eq(native));
            }
            turn.release(slot, outcome, Instant::now(), &mut expired)
        });
        drop(late);
    }
    fn exchange(
        &self,
        py: Python<'_>,
        physical: &mut PhysicalSession,
        budget: &mut IoBudget,
        delivery: bool,
    ) -> Result<(), OpError> {
        let limit = self
            .options
            .get()
            .config
            .inputs()
            .limits
            .result_memory_limit;
        let wire = physical.value.wire();
        let mut cmd = if delivery {
            PoolCommand::delivery(wire, limit)
        } else {
            PoolCommand::ping(wire, limit)
        }
        .map_err(|e| errors::initialize(py, e))?;
        loop {
            OpError::check(py, budget)?;
            match py
                .detach(|| cmd.advance(&mut physical.value, budget))
                .map_err(|e| errors::initialize(py, e))?
            {
                ControlStep::Ready(()) => return OpError::check(py, budget),
                ControlStep::Control => (),
            }
        }
    }
    fn setup(
        &self,
        py: Python<'_>,
        outer: Option<&IoBudget>,
        reset: Option<PhysicalSession>,
    ) -> Result<PhysicalSession, OpError> {
        let module = py.import("sqlaero._sqlaero")?;
        let started = Instant::now();
        let timing = if let Some(entry) = &reset {
            entry.timing
        } else {
            let mut bytes = [0; 4];
            getrandom::fill(&mut bytes)
                .map_err(|_| errors::internal_state(py, "Cannot sample connection lifetime"))?;
            Timing::new(started, self.config.max_lifetime, u32::from_ne_bytes(bytes))
        };
        let (conn, mut budget) = connection::configured(
            &module,
            self.options.get(),
            started,
            outer,
            reset.map(|entry| entry.value),
        )?;
        let mut physical = detach(py, &conn)?;
        physical.timing = timing;
        if physical.value.facts.has_delivery_baseline() {
            OpError::check(py, &budget)?;
        } else {
            self.exchange(py, &mut physical, &mut budget, true)?;
        }
        physical.timing.last_used = Instant::now();
        Ok(physical)
    }
    fn dial(
        &self,
        py: Python<'_>,
        dial: pool::Dial,
        outer: Option<&IoBudget>,
    ) -> Result<Option<(Slot, PhysicalSession)>, OpError> {
        match self.setup(py, outer, None) {
            Ok(entry) => {
                let (candidate, late) =
                    self.transition(|turn, _| match turn.connect_succeeded(dial, entry) {
                        Ok(candidate) => (Some(candidate), None),
                        Err(late) => (None, Some(late)),
                    });
                drop(late);
                candidate.ok_or_else(|| closed(py).into())
            }
            Err(error) => {
                let failure = match &error {
                    OpError::Signal(_) => Failure::Cancelled,
                    OpError::Failure(err) => Failure::Error(OpenError::capture(py, err)),
                };
                drop(self.transition(|turn, _| {
                    turn.connect_failed_with(dial, &failure, |error| error.clone_ref(py))
                }));
                Err(error)
            }
        }
    }
    fn open(&self, py: Python<'_>) -> PyResult<()> {
        let owner = loop {
            let mut node = None;
            let decision = self.transition(|turn, _| {
                turn.begin_open(Instant::now(), || SyncWaitNode::register(&mut node))
            });
            match decision.map_err(|_| errors::memory_error(py))? {
                Open::Ready => return Ok(()),
                Open::Closed => return Err(closed(py)),
                Open::Start(owner) => break owner,
                Open::Pending(ticket) => {
                    let node =
                        node.ok_or_else(|| errors::internal_state(py, "Missing open waiter"))?;
                    match self.wait(py, ticket, node, None)? {
                        Grant::Opened => return Ok(()),
                        Grant::Retry => continue,
                        Grant::Failed(error) => {
                            return Err(match error {
                                OpenError::Saved(saved) => saved.borrow(py).restore(py),
                                OpenError::CaptureFailed => errors::client(
                                    py,
                                    ClientErrorCode::InternalState,
                                    "Pool opening failed and its error could not be saved",
                                ),
                            });
                        }
                        _ => return Err(closed(py)),
                    }
                }
            }
        };
        loop {
            // Between dials only the opening owner can cancel. A dial in
            // progress settles its own interruption through connect_failed.
            if let Err(error) = py.check_signals() {
                drop(self.transition(|turn, _| turn.cancel_open(owner)));
                return Err(error);
            }
            let Some(dial) = self.transition(|turn, _| turn.warm(&owner)) else {
                break;
            };
            self.dial(py, dial, None)?;
        }
        if self
            .transition(|turn, _| turn.finish_open(&owner, Instant::now()))
            .is_some()
        {
            Ok(())
        } else {
            Err(closed(py))
        }
    }
    fn acquire(self: &Arc<Self>, py: Python<'_>) -> PyResult<Py<Connection>> {
        let start = Instant::now();
        let deadline = self
            .config
            .acquire_timeout
            .and_then(|d| start.checked_add(d));
        let mut budget = IoBudget::starting_at(
            start,
            TimeoutKind::PoolAcquire,
            self.config.acquire_timeout,
            None,
            None,
        );
        let epoch = self.transition(|turn, _| turn.epoch());
        let mut queue_timeout = false;
        let result = self.acquire_inner(py, epoch, deadline, &mut budget, &mut queue_timeout);
        if !queue_timeout
            && let Err(OpError::Failure(error)) = &result
            && acquire_deadline(error.value(py))
        {
            self.transition(|turn, _| turn.timeout(epoch));
        }
        result.map_err(PyErr::from)
    }
    fn acquire_inner(
        self: &Arc<Self>,
        py: Python<'_>,
        epoch: u64,
        deadline: Option<Instant>,
        budget: &mut IoBudget,
        queue_timeout: &mut bool,
    ) -> Result<Py<Connection>, OpError> {
        let cancel_unowned = |error: &OpError| {
            if matches!(error, OpError::Signal(_)) {
                self.transition(|turn, _| turn.cancel(epoch));
            }
        };
        py.check_signals()
            .map_err(OpError::Signal)
            .inspect_err(cancel_unowned)?;
        let mut node = None;
        let mut expired = Vec::new();
        let choice = self
            .transition(|turn, _| {
                turn.acquire_with(Instant::now(), &mut expired, || {
                    SyncWaitNode::register(&mut node)
                })
            })
            .map_err(|_| errors::memory_error(py))?;
        drop(expired);
        let choice = match choice {
            Acquire::RejectWaitLimit => {
                return Err(errors::client(
                    py,
                    ClientErrorCode::PoolWaitLimit,
                    "Pool waiting limit reached",
                )
                .into());
            }
            Acquire::Wait(ticket) => {
                let node =
                    node.ok_or_else(|| errors::internal_state(py, "Missing acquisition waiter"))?;
                let result = self.wait(py, ticket, node, deadline);
                *queue_timeout = matches!(result, Err(OpError::Failure(_)));
                match result? {
                    Grant::Connect(dial) => Acquire::Connect(dial),
                    Grant::Candidate(slot, item, ping) => Acquire::Candidate(slot, item, ping),
                    _ => return Err(closed(py).into()),
                }
            }
            immediate => immediate,
        };
        let (mut slot, mut physical) = match choice {
            Acquire::Connect(dial) => self
                .dial(py, dial, Some(budget))?
                .ok_or_else(|| closed(py))?,
            Acquire::Candidate(slot, mut physical, ping) => {
                if ping && let Err(error) = self.exchange(py, &mut physical, budget, false) {
                    drop(physical);
                    if matches!(error, OpError::Signal(_)) {
                        self.settle(slot, Return::Cancelled, None);
                        return Err(error);
                    }
                    if let Err(error) = OpError::check(py, budget) {
                        self.settle(slot, discard_reason(&error), None);
                        return Err(error);
                    }
                    let dial = self
                        .transition(|turn, _| turn.probe_failed(slot))
                        .ok_or_else(|| closed(py))?;
                    self.dial(py, dial, Some(budget))?
                        .ok_or_else(|| closed(py))?
                } else {
                    (slot, physical)
                }
            }
            _ => return Err(closed(py).into()),
        };
        loop {
            // A dial or probe can cross the lifetime boundary. Recheck under
            // the publication lock after all fallible wrapper preparation.
            let timing = physical.timing;
            let wrapped = (|| {
                OpError::check(py, budget)?;
                let conn = connection::checkout(
                    &py.import("sqlaero._sqlaero")?,
                    self.options.get(),
                    physical,
                )?;
                let wrapped = crate::py_util::py_new(py, conn)?;
                OpError::check(py, budget)?;
                Ok(wrapped)
            })();
            let conn = match wrapped {
                Ok(conn) => conn,
                Err(error) => {
                    self.settle(slot, discard_reason(&error), None);
                    return Err(error);
                }
            };
            let native = Arc::downgrade(&conn.get().native);
            let published = self.transition(|turn, active| {
                if active.try_reserve(1).is_err() {
                    return Err(slot);
                }
                let publication = turn.publish(slot, timing, Instant::now());
                if matches!(publication, Publication::Delivered(_)) {
                    active.push(native.clone());
                }
                Ok(publication)
            });
            match published {
                Ok(Publication::Delivered(slot)) => {
                    *lock(&conn.get().checkout) = Some(Checkout {
                        pool: self.clone(),
                        slot,
                        epoch,
                        native,
                    });
                    return Ok(conn);
                }
                Ok(Publication::Replace(dial)) => {
                    drop(conn);
                    if let Err(error) = OpError::check(py, budget) {
                        drop(self.transition(|turn, _| {
                            let grant = Grant::Connect(dial);
                            match error {
                                OpError::Signal(_) => turn.cancel_unclaimed(grant, Instant::now()),
                                OpError::Failure(_) => turn.relay_unclaimed(grant, Instant::now()),
                            }
                        }));
                        return Err(error);
                    }
                    (slot, physical) = self
                        .dial(py, dial, Some(budget))?
                        .ok_or_else(|| closed(py))?;
                }
                Ok(Publication::Closed(slot)) => {
                    self.settle(slot, Return::Discard, None);
                    return Err(closed(py).into());
                }
                Err(slot) => {
                    self.settle(slot, Return::Discard, None);
                    return Err(errors::memory_error(py).into());
                }
            }
        }
    }
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let (epoch, idle) = self.transition(|turn, _| (turn.epoch(), turn.close()));
        let input = self.options.get().config.inputs();
        let cancelled = |error| {
            self.transition(|turn, _| turn.cancel(epoch));
            error
        };
        for entry in idle {
            // A small QUIT often completes without a native control step.
            // Check between entries too, so interruption drops the rest locally.
            py.check_signals().map_err(cancelled)?;
            let native =
                NativeConnection::from_physical(entry, input.limits.total_result_memory_limit);
            if let Ok(lease) = native.try_close_command()
                && let Err(OpError::Signal(error)) = Connection::quit(py, lease, input.timeouts)
            {
                return Err(cancelled(error));
            }
            py.check_signals().map_err(cancelled)?;
        }
        Ok(())
    }
}
fn detach(py: Python<'_>, conn: &Connection) -> PyResult<PhysicalSession> {
    conn.native
        .try_close_command()
        .map_err(|e| errors::access(py, e))?
        .take_physical()
        .map_err(|e| errors::wire(py, e))
}
pub(crate) struct Checkout {
    pool: Arc<Shared>,
    slot: Slot,
    epoch: u64,
    native: Weak<NativeConnection>,
}
impl Checkout {
    fn settle(self, outcome: Return<Physical>) {
        self.pool.settle(self.slot, outcome, Some(&self.native));
    }
    pub(crate) fn discard(self) {
        self.settle(Return::Discard);
    }
    pub(crate) fn give_back(
        self,
        py: Python<'_>,
        physical: Option<PhysicalSession>,
        scheduled: bool,
    ) -> PyResult<()> {
        let Some(entry) = physical else {
            self.discard();
            return Ok(());
        };
        let plan = entry.value.facts.return_plan(
            scheduled,
            false,
            true,
            self.pool.snapshot().0 == State::Open,
        );
        let result = match plan {
            ReturnPlan::Discard => {
                drop(entry);
                self.discard();
                return Ok(());
            }
            ReturnPlan::ReuseClean => Ok(entry),
            ReturnPlan::Reset => self.pool.setup(py, None, Some(entry)),
            ReturnPlan::Rollback => (|| {
                let options = self.pool.options.get();
                let t = options.config.inputs().timeouts;
                let mut budget = IoBudget::new(TimeoutKind::Connect, t.connect, t.read, t.write);
                let conn = connection::checkout(&py.import("sqlaero._sqlaero")?, options, entry)?;
                // No new user statement can run here. Leave deferred statement
                // closes queued for the next checkout's first command.
                let mut lease = conn
                    .native
                    .try_command()
                    .map_err(|e| errors::access(py, e))?;
                conn.control_operation(
                    py,
                    &mut lease,
                    b"ROLLBACK AND NO CHAIN NO RELEASE",
                    &mut budget,
                    &mut ControlAttempt::default(),
                )?;
                drop(lease);
                detach(py, &conn).map_err(OpError::from)
            })(),
        };
        match result {
            Ok(entry) => self.settle(Return::Idle(entry, !matches!(plan, ReturnPlan::ReuseClean))),
            Err(error) => {
                self.settle(discard_reason(&error));
                if let OpError::Signal(error) = error {
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}
impl Connection {
    pub(crate) fn retire_inherited(&self) {
        let ticket = lock(&self.checkout).take();
        if let Some(ticket) = ticket {
            ticket.pool.transition(|_, _| ());
        }
        self.native.retire();
    }

    pub(crate) fn force_discard(&self) {
        self.retire_checkout(false);
    }

    pub(crate) fn cancel_checkout(&self) {
        self.retire_checkout(true);
    }

    fn retire_checkout(&self, cancelled: bool) {
        let mut checkout = lock(&self.checkout);
        let Some(ticket) = checkout.take() else {
            return;
        };
        // The marking thread and the final wire permit share one settlement.
        // Neither the callback nor the pool keeps the native checkout alive.
        let pending = Mutex::new(Some(ticket));
        let settle: Settlement = Arc::new(move |physical| {
            drop(physical);
            let ticket = lock(&pending).take();
            if let Some(ticket) = ticket {
                ticket.settle(if cancelled {
                    Return::Cancelled
                } else {
                    Return::Discard
                });
            }
        });
        let claim = self.native.destroy_on_finish(settle.clone());
        drop(checkout);
        if let Claim::Claimed(entry) = claim {
            settle(entry);
        }
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(ticket) = self
            .checkout
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            self.native.retire();
            if self.inherited() {
                ticket.pool.transition(|_, _| ());
                return;
            }
            ticket.settle(Return::Leak);
            warn(c"Unreturned pooled Connection was discarded");
        }
    }
}
/// A synchronous pool with lazy checkout and optional explicit warmup.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Pool {
    shared: Arc<Shared>,
}
impl Drop for Pool {
    fn drop(&mut self) {
        if lock(&self.shared.state).core.warn_on_drop() {
            drop(self.shared.transition(|turn, _| turn.close()));
            warn(c"Open Pool was collected without close()");
        }
    }
}
fn size(py: Python<'_>, arg: Argument<'_>, default: usize) -> PyResult<usize> {
    let Some(value) = arg.0 else {
        return Ok(default);
    };
    if !value.is_exact_instance_of::<PyInt>() {
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "Pool sizes require exact integers",
        ));
    }
    value
        .extract()
        .map_err(|_| errors::builtin_message::<PyValueError>(py, "Pool size is out of range"))
}
fn duration(value: Argument<'_>, name: &str, default: u64) -> PyResult<Option<Duration>> {
    if value.0.is_none() {
        return Ok(Some(Duration::from_secs(default)));
    }
    config::timeout(value.0.as_ref(), name)
}
pub(crate) fn pool_config(
    py: Python<'_>,
    min_size: Argument<'_>,
    max_size: Argument<'_>,
    acquire_timeout: Argument<'_>,
    max_idle_time: Argument<'_>,
    max_lifetime: Argument<'_>,
    max_waiting: Argument<'_>,
) -> PyResult<PoolConfig> {
    Ok(PoolConfig {
        min_size: size(py, min_size, 1)?,
        max_size: size(py, max_size, 10)?,
        acquire_timeout: duration(acquire_timeout, "acquire_timeout", 30)?,
        max_idle_time: duration(max_idle_time, "max_idle_time", 600)?,
        max_lifetime: duration(max_lifetime, "max_lifetime", 3600)?,
        max_waiting: if max_waiting.0.as_ref().is_none_or(|v| v.is_none()) {
            None
        } else {
            Some(size(py, max_waiting, 0)?)
        },
    })
}
#[pymethods]
impl Pool {
    fn __traverse__(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.shared.options)?;
        // Synchronous physical sessions contain no interpreter references.
        for value in lock(&self.shared.state).core.retained_values() {
            if let Err(OpenError::Saved(owner)) = value {
                visit.call(owner)?;
            }
        }
        Ok(())
    }
    fn __clear__(&self) {
        drop(self.shared.transition(|turn, _| turn.close()));
    }

    #[new]
    #[pyo3(signature=(options,/,*,min_size=Argument::default(),max_size=Argument::default(),acquire_timeout=Argument::default(),max_idle_time=Argument::default(),max_lifetime=Argument::default(),max_waiting=Argument::default()),text_signature="(options, /, *, min_size=1, max_size=10, acquire_timeout=30, max_idle_time=600, max_lifetime=3600, max_waiting=None)")]
    fn new(
        options: Bound<'_, ConnectOptions>,
        min_size: Argument<'_>,
        max_size: Argument<'_>,
        acquire_timeout: Argument<'_>,
        max_idle_time: Argument<'_>,
        max_lifetime: Argument<'_>,
        max_waiting: Argument<'_>,
    ) -> PyResult<Self> {
        let py = options.py();
        let config = pool_config(
            py,
            min_size,
            max_size,
            acquire_timeout,
            max_idle_time,
            max_lifetime,
            max_waiting,
        )?;
        let core = pool::Pool::new(config, process::id())
            .map_err(|msg| errors::builtin_message::<PyValueError>(py, msg))?;
        Ok(Self {
            shared: Arc::new(Shared {
                options: options.unbind(),
                config,
                state: Mutex::new(StateLock {
                    core,
                    active: Vec::new(),
                    epoch: 0,
                }),
            }),
        })
    }
    /// Immutable connection settings shared by new sessions.
    #[getter]
    fn options(&self, py: Python<'_>) -> Py<ConnectOptions> {
        self.shared.options.clone_ref(py)
    }
    /// Minimum number of connections requested during warmup.
    #[getter]
    fn min_size(&self) -> usize {
        self.shared.config.min_size
    }
    /// Maximum number of concurrent pool slots.
    #[getter]
    fn max_size(&self) -> usize {
        self.shared.config.max_size
    }
    /// Maximum queued borrowers, or None for no queue limit.
    #[getter]
    fn max_waiting(&self) -> Option<usize> {
        self.shared.config.max_waiting
    }
    /// Whether the pool has stopped accepting checkouts.
    #[getter]
    fn closed(&self) -> bool {
        self.shared.snapshot().0 == State::Closed
    }
    /// Warm the minimum number of connections once.
    fn open(&self, py: Python<'_>) -> PyResult<()> {
        self.shared.open(py)
    }
    /// Stop accepting checkouts and close idle sessions.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        self.shared.close(py)
    }
    /// Borrow a new logical connection until close or context exit.
    fn acquire(&self, py: Python<'_>) -> PyResult<Py<Connection>> {
        self.shared.acquire(py)
    }
    /// Return a context manager that yields a Connection inside a transaction.
    fn transaction(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<PoolTransaction> {
        if slf.closed() {
            return Err(closed(py));
        }
        Ok(PoolTransaction {
            pool: slf.into(),
            scope: Mutex::new(None),
            entered: std::sync::atomic::AtomicBool::new(false),
        })
    }
    /// Copy the current counters into an immutable snapshot.
    fn stats(&self) -> PoolStats {
        PoolStats(self.shared.snapshot().1)
    }
    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        slf.open(slf.py())?;
        Ok(slf)
    }
    /// Close the pool and preserve the primary exception.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __exit__(
        &self,
        py: Python<'_>,
        typ: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        traceback: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let _ = (typ, traceback);
        match self.close(py) {
            Err(error) if !value.is_none() => {
                errors::additional(py, &PyErr::from_value(value.clone()), error, "pool.close");
                Ok(())
            }
            result => result,
        }
    }
    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        errors::message(
            py,
            format_args!(
                "Pool(min_size={}, max_size={}, closed={})",
                self.min_size(),
                self.max_size(),
                self.closed()
            ),
        )
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "Pool objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }
    /// Checkout timeout in seconds, or None for no deadline.
    #[getter]
    fn acquire_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.shared.config.acquire_timeout)
    }
    /// Idle expiry in seconds, or None to disable idle expiry.
    #[getter]
    fn max_idle_time<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.shared.config.max_idle_time)
    }
    /// Session lifetime in seconds, or None to disable age expiry.
    #[getter]
    fn max_lifetime<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.shared.config.max_lifetime)
    }
}
/// Immutable point-in-time pool counters.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct PoolStats(pub(crate) pool::PoolStats);

impl std::fmt::Debug for PoolStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolStats")
            .field("total", &self.total())
            .field("idle", &self.idle())
            .field("in_use", &self.in_use())
            .field("connecting", &self.connecting())
            .field("waiting", &self.waiting())
            .field("acquires", &self.acquires())
            .field("waits", &self.waits())
            .field("wait_seconds", &self.wait_seconds())
            .field("timeouts", &self.timeouts())
            .field("rejections", &self.rejections())
            .field("cancellations", &self.cancellations())
            .field("connects", &self.connects())
            .field("connect_errors", &self.connect_errors())
            .field("resets", &self.resets())
            .field("discards", &self.discards())
            .field("expirations", &self.expirations())
            .field("leaks", &self.leaks())
            .finish()
    }
}

#[pymethods]
impl PoolStats {
    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        errors::message(py, format_args!("{self:?}"))
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "Pool objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }
    /// Current total number of pool slots.
    #[getter]
    fn total(&self) -> usize {
        self.0.total
    }
    /// Sessions available for checkout.
    #[getter]
    fn idle(&self) -> usize {
        self.0.idle
    }
    /// Sessions currently checked out.
    #[getter]
    fn in_use(&self) -> usize {
        self.0.in_use
    }
    /// Sessions currently being established.
    #[getter]
    fn connecting(&self) -> usize {
        self.0.connecting
    }
    /// Borrowers currently queued.
    #[getter]
    fn waiting(&self) -> usize {
        self.0.waiting
    }
    /// Successful checkouts.
    #[getter]
    fn acquires(&self) -> u64 {
        self.0.acquires
    }
    /// Requests that entered the wait queue.
    #[getter]
    fn waits(&self) -> u64 {
        self.0.waits
    }
    /// Cumulative time spent waiting in seconds.
    #[getter]
    fn wait_seconds(&self) -> f64 {
        self.0.wait_seconds
    }
    /// Checkout requests that timed out.
    #[getter]
    fn timeouts(&self) -> u64 {
        self.0.timeouts
    }
    /// Requests rejected at the queue limit.
    #[getter]
    fn rejections(&self) -> u64 {
        self.0.rejections
    }
    /// Synchronous signal interruptions and asynchronous cancellations of pool operations, including commands that retire a checkout.
    #[getter]
    fn cancellations(&self) -> u64 {
        self.0.cancellations
    }
    /// Successful physical connections.
    #[getter]
    fn connects(&self) -> u64 {
        self.0.connects
    }
    /// Failed connection attempts.
    #[getter]
    fn connect_errors(&self) -> u64 {
        self.0.connect_errors
    }
    /// Successful session resets.
    #[getter]
    fn resets(&self) -> u64 {
        self.0.resets
    }
    /// Sessions discarded by the pool.
    #[getter]
    fn discards(&self) -> u64 {
        self.0.discards
    }
    /// Sessions retired by expiry policy.
    #[getter]
    fn expirations(&self) -> u64 {
        self.0.expirations
    }
    /// Leaked checkouts detected by the pool.
    #[getter]
    fn leaks(&self) -> u64 {
        self.0.leaks
    }
}
#[pyclass(frozen, module = "sqlaero._sqlaero", name = "_PoolTransaction")]
pub(crate) struct PoolTransaction {
    pool: Py<Pool>,
    scope: Mutex<Option<Transaction>>,
    entered: std::sync::atomic::AtomicBool,
}
#[pymethods]
impl PoolTransaction {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "_PoolTransaction objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    fn __enter__(&self, py: Python<'_>) -> PyResult<Py<Connection>> {
        if self.entered.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Transaction was already entered",
            ));
        }
        let conn = self.pool.get().acquire(py)?;
        let scope = Transaction::new(
            conn.clone_ref(py),
            conn.get().transaction_scope.clone(),
            crate::cursor::CursorFormat::Tuple,
            false,
            false,
        );
        if let Err(error) = scope.begin_scope(py, true) {
            match &error {
                OpError::Signal(_) => conn.get().cancel_checkout(),
                OpError::Failure(_) => conn.get().force_discard(),
            }
            return Err(error.into());
        }
        let old = lock(&self.scope).replace(scope);
        drop(old);
        Ok(conn)
    }
    /// Finish the transaction and return the checkout, preserving the primary exception.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __exit__(
        &self,
        py: Python<'_>,
        typ: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        traceback: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let _ = (typ, traceback);
        let scope = lock(&self.scope).take();
        let scope = scope.ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::SessionState,
                "No active pool transaction",
            )
        })?;
        let exit = scope.finish_scope(py, value, true);
        let conn = scope.connection.get();
        // A retired checkout already accounted for the signal via Return::Cancelled.
        if exit.as_ref().is_ok_and(|exit| exit.interrupted) {
            let active = lock(&conn.checkout)
                .as_ref()
                .map(|ticket| (ticket.pool.clone(), ticket.epoch));
            if let Some((pool, epoch)) = active {
                pool.transition(|turn, _| turn.cancel(epoch));
            }
        }
        let confirmed = exit.as_ref().is_ok_and(|exit| exit.commit_confirmed);
        let result = exit.and_then(|exit| exit.result);
        if let Err(error) = conn.close_impl(py) {
            conn.force_discard();
            if value.is_none() && result.is_ok() {
                if confirmed {
                    errors::note(py, &error, crate::transaction::COMMIT_CONFIRMED);
                }
                return Err(error);
            }
            let primary = match &result {
                Err(primary) => primary.clone_ref(py),
                Ok(_) => PyErr::from_value(value.clone()),
            };
            errors::additional(py, &primary, error, "connection.close");
        }
        result
    }
}
