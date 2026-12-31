#![deny(unsafe_code)]
//! Loop-owned pool operations over the shared FIFO state machine.
use crate::{
    async_bridge::{self, Acquire, BoundLoop, Operation, Settlement, Step, Wake},
    async_connection::{self, AsyncConnection, Job, Kind, Registration},
    async_rt,
    async_transaction::Transaction,
    config::{self, Argument},
    connect_options::ConnectOptions,
    connection, errors,
    pool::{OpenError, PoolStats, closed, pool_config},
    py_util,
};
use pyo3::{
    class::{PyTraverseError, PyVisit},
    exceptions::{PyException, PyResourceWarning, PyValueError},
    prelude::*,
};
use sqlaero_core::{
    error::ClientErrorCode,
    pool::{
        self, Entry, Exit, Failure, Grant, Open, PoolConfig, Return, Slot, State, Timing, Waiter,
    },
    session::{initialize::Initialize, state::ReturnPlan},
    transport::deadline::{IoBudget, TimeoutKind},
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    process::id,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::task::AbortHandle;

type Conn = Py<AsyncConnection>;
// A detached Tokio thread cannot rely on a deferred Py_DECREF to close a socket.
struct PooledConn {
    connection: Conn,
    armed: bool,
}
impl PooledConn {
    fn new(connection: Conn) -> Self {
        Self {
            connection,
            armed: true,
        }
    }
    fn deliver(mut self, py: Python<'_>) -> Conn {
        self.armed = false;
        self.connection.clone_ref(py)
    }
}
impl Drop for PooledConn {
    fn drop(&mut self) {
        if self.armed {
            self.connection.get().retire();
        }
    }
}
type Transfer = Grant<PooledConn, OpenError>;
fn visit_grant(visit: &PyVisit<'_>, grant: &Transfer) -> Result<(), PyTraverseError> {
    match grant {
        Grant::Candidate(_, entry, _) => visit.call(&entry.value.connection),
        Grant::Failed(OpenError::Saved(owner)) => visit.call(owner),
        _ => Ok(()),
    }
}
type Sender = std::sync::Weak<Node>;
type Turn<'a> = pool::Turn<'a, PooledConn, Sender, OpenError>;
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
fn inactive(py: Python<'_>) -> PyErr {
    errors::client(py, ClientErrorCode::PoolState, "Inactive pool operation")
}
fn warn(message: &std::ffi::CStr) {
    if !async_rt::is_exiting() {
        Python::try_attach(|py| {
            if !async_rt::is_exiting() {
                let _ = PyErr::warn(py, &py.get_type::<PyResourceWarning>(), message, 1);
            }
        });
    }
}
// Leaf lock. Neither node settlement nor runtime operations run under it.
#[derive(Default)]
struct WaitTimers {
    slots: Vec<TimerSlot>,
    free: Vec<usize>,
    heap: Vec<usize>,
    seq: u64,
    armed: Option<ArmedTimer>,
    sealed: bool,
}

struct TimerSlot {
    key: (Instant, u64),
    node: Sender,
    position: usize,
}

struct ArmedTimer {
    deadline: Instant,
    abort: AbortHandle,
    id: u64,
    runtime_gen: u64,
}

impl WaitTimers {
    fn swap(&mut self, a: usize, b: usize) {
        self.heap.swap(a, b);
        self.slots[self.heap[a]].position = a;
        self.slots[self.heap[b]].position = b;
    }

    fn earlier(&self, a: usize, b: usize) -> bool {
        self.slots[self.heap[a]].key < self.slots[self.heap[b]].key
    }

    fn rise(&mut self, mut pos: usize) {
        while pos > 0 {
            let parent = (pos - 1) / 2;
            if !self.earlier(pos, parent) {
                break;
            }
            self.swap(pos, parent);
            pos = parent;
        }
    }

    fn insert(
        &mut self,
        node: &Arc<Node>,
        deadline: Instant,
    ) -> Result<(usize, u64), std::collections::TryReserveError> {
        self.heap.try_reserve(1)?;
        if self.free.is_empty() {
            self.slots.try_reserve(1)?;
            // Every occupied slot must be recyclable without allocating.
            self.free.try_reserve(self.slots.len() + 1)?;
        }
        self.seq = self.seq.wrapping_add(1);
        let position = self.heap.len();
        let slot = TimerSlot {
            key: (deadline, self.seq),
            node: Arc::downgrade(node),
            position,
        };
        let index = match self.free.pop() {
            Some(index) => {
                self.slots[index] = slot;
                index
            }
            None => {
                self.slots.push(slot);
                self.slots.len() - 1
            }
        };
        self.heap.push(index);
        self.rise(position);
        Ok((index, self.seq))
    }

    fn remove(&mut self, index: usize) -> Sender {
        let mut pos = self.slots[index].position;
        self.heap.swap_remove(pos);
        self.free.push(index);
        let node = std::mem::take(&mut self.slots[index].node);
        self.slots[index].position = usize::MAX;
        if pos < self.heap.len() {
            self.slots[self.heap[pos]].position = pos;
            if pos > 0 && self.earlier(pos, (pos - 1) / 2) {
                self.rise(pos);
            } else {
                while pos < self.heap.len() / 2 {
                    let left = 2 * pos + 1;
                    let right = left + 1;
                    let child = if right < self.heap.len() && self.earlier(right, left) {
                        right
                    } else {
                        left
                    };
                    if !self.earlier(child, pos) {
                        break;
                    }
                    self.swap(child, pos);
                    pos = child;
                }
            }
        }
        if self.heap.is_empty() && self.slots.capacity() > 64 {
            self.slots = Vec::new();
            self.free = Vec::new();
            self.heap = Vec::new();
        }
        node
    }

    fn covers(&self, deadline: Instant, generation: u64) -> bool {
        self.armed
            .as_ref()
            .is_some_and(|task| task.runtime_gen == generation && task.deadline <= deadline)
    }

    fn active(&self, id: u64) -> bool {
        self.armed.as_ref().is_some_and(|task| task.id == id)
    }
}

// The worker owns the drain until it observes an empty queue under the
// pool lock. Each settled ticket lends its own link, so enqueue cannot fail
// allocation or retain peak capacity. Never notify or abandon under the lock.
#[derive(Default)]
struct TimerNotices {
    head: Option<Arc<Node>>,
    tail: Option<Arc<Node>>,
    running: bool,
}

impl TimerNotices {
    fn push(&mut self, node: &Arc<Node>) -> bool {
        if let Some(last) = self.tail.replace(node.clone()) {
            *lock(&last.next_notice) = Some(node.clone());
        } else {
            self.head = Some(node.clone());
        }
        !std::mem::replace(&mut self.running, true)
    }

    fn pop(&mut self) -> Option<Arc<Node>> {
        let node = self.head.take()?;
        self.head = lock(&node.next_notice).take();
        if self.head.is_none() {
            self.tail = None;
        }
        Some(node)
    }
}

struct NoticeWorker {
    pool: Option<Arc<Shared>>,
    current: Option<Arc<Node>>,
}

impl NoticeWorker {
    fn enqueue(node: &Arc<Node>) {
        if !lock(&node.pool.notices).push(node) {
            return;
        }
        let worker = Self {
            pool: Some(node.pool.clone()),
            current: None,
        };
        if let Some(runtime) = async_rt::current()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let slots = runtime.notices.clone();
            let _ = catch_unwind(AssertUnwindSafe(|| handle.spawn(worker.run(slots))));
        }
    }

    async fn run(mut self, slots: Arc<tokio::sync::Semaphore>) {
        // Rejoin the fair semaphore after each bounded batch. The blocking
        // closure owns both the permit and the drain even if its join is lost.
        while self.pool.is_some() && async_rt::open() {
            let Ok(permit) = slots.clone().acquire_owned().await else {
                return;
            };
            let Ok(worker) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                self.deliver_batch();
                self
            })
            .await
            else {
                return;
            };
            self = worker;
        }
    }

    fn deliver_batch(&mut self) {
        let Some(pool) = &self.pool else { return };
        for _ in 0..16 {
            let mut notices = lock(&pool.notices);
            self.current = notices.pop();
            let Some(node) = &self.current else {
                notices.running = false;
                drop(notices);
                self.pool = None;
                return;
            };
            drop(notices);
            let posted = async_rt::open()
                && catch_unwind(AssertUnwindSafe(|| async_bridge::notify(node, None)))
                    .unwrap_or(false);
            if !posted {
                node.abandon();
            }
            self.current = None;
        }
    }
}

impl Drop for NoticeWorker {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let mut pending = std::mem::take(&mut *lock(&pool.notices));
            if let Some(node) = self.current.take() {
                node.abandon();
            }
            while let Some(node) = pending.pop() {
                node.abandon();
            }
        }
    }
}

struct TimerTask {
    pool: std::sync::Weak<Shared>,
    id: u64,
}

impl TimerTask {
    fn drain(&self, failed: bool) {
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        let old = {
            let mut timers = lock(&pool.timers);
            if !timers.active(self.id) {
                return;
            }
            let seq = timers.seq;
            std::mem::replace(
                &mut *timers,
                WaitTimers {
                    seq,
                    ..WaitTimers::default()
                },
            )
        };
        for slot in old.slots {
            if let Some(node) = slot.node.upgrade()
                && node.settle_timer(QueueOutcome::Fault, Exit::Cancelled)
            {
                if failed && async_rt::open() {
                    NoticeWorker::enqueue(&node);
                } else {
                    node.abandon();
                }
            }
        }
    }

    async fn run(self, mut deadline: Instant, starter: Sender) {
        // The registering node stays locked until the new arm is published.
        // Never retain a node or the pool across a sleep.
        if let Some(node) = starter.upgrade() {
            drop(lock(&node.state));
        }
        loop {
            if deadline > Instant::now() {
                tokio::time::sleep_until(deadline.into()).await;
            }
            let Some(pool) = self.pool.upgrade() else {
                return;
            };
            let mut due = [const { None }; 16];
            let next = {
                let mut timers = lock(&pool.timers);
                if !timers.active(self.id) {
                    return;
                }
                let now = Instant::now();
                for item in &mut due {
                    let Some(&index) = timers.heap.first() else {
                        break;
                    };
                    if timers.slots[index].key.0 > now {
                        break;
                    }
                    *item = timers.remove(index).upgrade();
                }
                let next = timers.heap.first().map(|&i| timers.slots[i].key.0);
                if let Some(next) = next {
                    if let Some(armed) = &mut timers.armed {
                        armed.deadline = next;
                    }
                } else {
                    timers.armed = None;
                }
                next
            };
            for node in due.into_iter().flatten() {
                if node.settle_timer(QueueOutcome::TimedOut, Exit::Timeout) {
                    NoticeWorker::enqueue(&node);
                }
            }
            let Some(next) = next else { return };
            deadline = next;
        }
    }
}

impl Drop for TimerTask {
    fn drop(&mut self) {
        if !async_rt::open() {
            self.drain(false);
        }
    }
}

impl Shared {
    fn disarm(&self, (index, seq): (usize, u64)) {
        let old = {
            let mut timers = lock(&self.timers);
            if timers
                .slots
                .get(index)
                .is_none_or(|s| s.key.1 != seq || s.position == usize::MAX)
            {
                return;
            }
            timers.remove(index);
            if !timers.heap.is_empty() {
                return;
            }
            timers.armed.take()
        };
        if let Some(old) = old {
            old.abort.abort();
        }
    }

    fn seal_timers(&self) {
        let old = std::mem::replace(
            &mut *lock(&self.timers),
            WaitTimers {
                sealed: true,
                ..WaitTimers::default()
            },
        );
        if let Some(old) = old.armed {
            old.abort.abort();
        }
    }
}

struct Shared {
    timers: Mutex<WaitTimers>,
    notices: Mutex<TimerNotices>,
    core: Mutex<pool::Pool<PooledConn, Sender, OpenError>>,
    owner: Mutex<Option<(u32, Py<BoundLoop>)>>,
    config: PoolConfig,
    options: Py<ConnectOptions>,
}
impl Shared {
    // A sender may lose its receiver between dispatch and notification. Relay
    // the unique payload under the same lock, but never notify under that lock.
    fn turn<R>(&self, action: impl FnOnce(&mut Turn<'_>) -> R) -> R {
        self.dispatch(None, action)
    }
    fn dispatch<R>(&self, local: Option<Python<'_>>, action: impl FnOnce(&mut Turn<'_>) -> R) -> R {
        let (result, mut wake, inherited) = {
            let mut core = lock(&self.core);
            let (mut turn, inherited) = core.enter(id());
            (action(&mut turn), turn.pop_wakeup(), inherited)
        };
        drop(inherited);
        while let Some(item) = wake {
            let missed = match item.waiter.upgrade() {
                Some(node) => node.grant(item.grant, local),
                None => Some((None, item.grant)),
            };
            let (next, retired) = {
                let mut core = lock(&self.core);
                let (mut turn, _) = core.enter(id());
                let retired = missed.map(|(ticket, grant)| {
                    let now = Instant::now();
                    if let Some(ticket) = ticket {
                        turn.leave_queue(ticket, now, Exit::Cancelled);
                    }
                    turn.relay_unclaimed(grant, now)
                });
                (turn.pop_wakeup(), retired)
            };
            drop(retired);
            wake = next;
        }
        result
    }
    fn snapshot(&self) -> (State, pool::PoolStats) {
        self.turn(|turn| turn.snapshot())
    }
    fn bind(&self, py: Python<'_>) -> PyResult<Py<BoundLoop>> {
        let existing = lock(&self.owner)
            .as_ref()
            .filter(|(pid, _)| *pid == id())
            .map(|(_, owner)| owner.clone_ref(py));
        if let Some(owner) = existing {
            owner.get().check(py)?;
            return Ok(owner);
        }
        let current = crate::py_util::py_new(py, BoundLoop::pool(py)?)?;
        let (owner, old) = {
            let mut bound = lock(&self.owner);
            let old = if bound.as_ref().is_some_and(|(pid, _)| *pid != id()) {
                bound.take()
            } else {
                None
            };
            if let Some((_, existing)) = &*bound {
                (existing.clone_ref(py), Some((id(), current)))
            } else {
                *bound = Some((id(), current.clone_ref(py)));
                (current, old)
            }
        };
        drop(old);
        owner.get().check(py)?;
        Ok(owner)
    }
    fn release(&self, slot: Slot, outcome: Return<PooledConn>) {
        self.return_slot(None, slot, outcome);
    }
    fn return_slot(&self, local: Option<Python<'_>>, slot: Slot, outcome: Return<PooledConn>) {
        let mut expired = Vec::new();
        drop(self.dispatch(local, |turn| {
            turn.release(slot, outcome, Instant::now(), &mut expired)
        }));
    }
    fn revoke(&self, ticket: Waiter, grant: Option<Transfer>, reason: Exit) {
        drop(self.turn(|turn| {
            let now = Instant::now();
            (
                turn.leave_queue(ticket, now, reason),
                grant.map(|g| turn.relay_unclaimed(g, now)),
            )
        }));
    }
}

// The FIFO and timer hold weak references. Only the Python operation owns
// the ticket. Dispatch can arrive before _start has returned the ticket.
struct Node {
    pool: Arc<Shared>,
    owner: Py<BoundLoop>,
    pid: u32,
    start: Instant,
    state: Mutex<QueueState>,
    next_notice: Mutex<Option<Arc<Node>>>,
}
#[derive(Default)]
struct QueueState {
    ticket: Option<Waiter>,
    future: Option<async_bridge::Waiter>,
    notified: bool,
    generation: u64,
    timer: Option<(usize, u64)>,
    outcome: QueueOutcome,
}
#[derive(Default)]
enum QueueOutcome {
    #[default]
    Waiting,
    Granted(Transfer),
    TimedOut,
    Fault,
    Finished,
}

impl Node {
    fn grant(
        self: &Arc<Self>,
        grant: Transfer,
        local: Option<Python<'_>>,
    ) -> Option<(Option<Waiter>, Transfer)> {
        let (waiting, timer) = {
            let mut state = lock(&self.state);
            if !matches!(state.outcome, QueueOutcome::Waiting) {
                return Some((None, grant));
            }
            state.outcome = QueueOutcome::Granted(grant);
            (state.future.is_some(), state.timer.take())
        };
        if let Some(timer) = timer {
            self.pool.disarm(timer);
        }
        let local = local.filter(|py| self.owner.get().check(*py).is_ok());
        if waiting && !async_bridge::notify(self, local) {
            // Preserve iterative dispatch for a queue full of dead receivers.
            let old = self.take(true)?;
            if let QueueOutcome::Granted(grant) = old.outcome {
                return Some((old.ticket, grant));
            }
        }
        None
    }

    fn settle_timer(&self, outcome: QueueOutcome, reason: Exit) -> bool {
        let ticket = {
            let mut state = lock(&self.state);
            if !matches!(state.outcome, QueueOutcome::Waiting) {
                return false;
            }
            state.timer = None;
            state.outcome = outcome;
            state.ticket.take()
        };
        if let Some(ticket) = ticket {
            // Leaving the FIFO creates no wakeups. A concurrent dispatcher
            // owns any ready grants; popping one here could attach Python.
            let retired = {
                let mut core = lock(&self.pool.core);
                let (mut turn, inherited) = core.enter(id());
                (turn.leave_queue(ticket, Instant::now(), reason), inherited)
            };
            drop(retired);
        }
        true
    }

    fn take(&self, unconfirmed_only: bool) -> Option<QueueState> {
        let mut state = lock(&self.state);
        if matches!(state.outcome, QueueOutcome::Finished) || (unconfirmed_only && state.notified) {
            return None;
        }
        Some(std::mem::replace(
            &mut *state,
            QueueState {
                outcome: QueueOutcome::Finished,
                ..QueueState::default()
            },
        ))
    }

    fn release(&self, old: QueueState) {
        if let Some(timer) = old.timer {
            self.pool.disarm(timer)
        }
        if let Some(ticket) = old.ticket {
            let grant = match old.outcome {
                QueueOutcome::Granted(Grant::Candidate(slot, entry, _))
                    if entry.value.connection.get().native.is_closed() =>
                {
                    drop(entry);
                    self.pool.release(slot, Return::Discard);
                    None
                }
                QueueOutcome::Granted(grant) => Some(grant),
                _ => None,
            };
            self.pool.revoke(ticket, grant, Exit::Cancelled);
        }
    }
    fn cancel(&self) {
        if let Some(old) = self.take(false) {
            self.release(old)
        }
    }
}

impl Wake for Node {
    fn shutdown(&self) {
        self.cancel()
    }
    fn pid(&self) -> u32 {
        self.pid
    }
    fn pending(&self) -> Option<async_bridge::Waiter> {
        let state = lock(&self.state);
        if state.notified
            || matches!(
                state.outcome,
                QueueOutcome::Waiting | QueueOutcome::Finished
            )
        {
            return None;
        }
        state.future.clone()
    }
    fn confirm(&self) -> Option<u64> {
        let mut state = lock(&self.state);
        if state.notified
            || matches!(
                state.outcome,
                QueueOutcome::Waiting | QueueOutcome::Finished
            )
        {
            return None;
        }
        state.generation = state.generation.wrapping_add(1);
        state.notified = true;
        Some(state.generation)
    }
    fn revoke_confirmation(&self, generation: u64) -> bool {
        let mut state = lock(&self.state);
        if !state.notified
            || state.generation != generation
            || matches!(state.outcome, QueueOutcome::Finished)
        {
            return false;
        }
        state.notified = false;
        true
    }
    fn abandon(&self) {
        if let Some(old) = self.take(true) {
            self.release(old)
        }
    }
    fn fault(self: Arc<Self>) {
        let old = {
            let mut state = lock(&self.state);
            if state.notified
                || matches!(state.outcome, QueueOutcome::Finished | QueueOutcome::Fault)
            {
                return;
            }
            let future = state.future.take();
            std::mem::replace(
                &mut *state,
                QueueState {
                    future,
                    outcome: QueueOutcome::Fault,
                    ..QueueState::default()
                },
            )
        };
        self.release(old);
        if !async_bridge::notify(&self, None) {
            self.abandon()
        }
    }
}

/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<PoolStep>(py)?;
    crate::class_type::<async_bridge::RemoteFailure>(py)?;
    crate::class_type::<BorrowStep>(py)?;
    crate::class_type::<WarmStep>(py)?;
    crate::class_type::<ReturnStep>(py)?;
    crate::class_type::<PoolTransactionStep>(py)?;
    crate::class_type::<Warmup>(py)?;
    crate::class_type::<Request>(py)?;
    crate::class_type::<Cleanup>(py)?;
    Ok(())
}

#[pyclass(frozen, name = "_PoolWait", module = "sqlaero._sqlaero")]
pub(crate) struct QueueWait {
    node: Arc<Node>,
    timeout: Option<Duration>,
}
impl Drop for QueueWait {
    fn drop(&mut self) {
        self.node.cancel();
    }
}
#[pymethods]
impl QueueWait {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.node.owner)?;
        let state = lock(&self.node.state);
        if let Some(future) = &state.future {
            visit.call(future.as_ref())?;
        }
        if let QueueOutcome::Granted(grant) = &state.outcome {
            visit_grant(&visit, grant)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        self.node.cancel();
    }
    fn cancel(&self) {
        self.node.cancel();
    }
    fn start(&self, future: &Bound<'_, PyAny>) -> PyResult<()> {
        let py = future.py();
        let node = &self.node;
        node.owner.get().check(py)?;
        let reference = async_bridge::bind_waiter(future, node)?;
        let runtime = async_rt::ensure_runtime(py)?;
        let mut state = lock(&node.state);
        if matches!(state.outcome, QueueOutcome::Granted(_)) && state.future.is_none() {
            state.future = Some(reference);
            drop(state);
            if !async_bridge::notify(node, Some(py)) {
                node.abandon();
                return Err(async_rt::internal(py));
            }
            return Ok(());
        }
        if !matches!(state.outcome, QueueOutcome::Waiting) || state.future.is_some() {
            drop(state);
            return Err(inactive(py));
        }
        state.future = Some(reference);
        let Some(duration) = self.timeout else {
            return Ok(());
        };
        let Some(deadline) = node.start.checked_add(duration) else {
            drop(state);
            return Err(async_rt::internal(py));
        };
        if deadline <= Instant::now() {
            drop(state);
            if node.settle_timer(QueueOutcome::TimedOut, Exit::Timeout)
                && !async_bridge::notify(node, Some(py))
            {
                node.abandon();
                return Err(async_rt::internal(py));
            }
            return Ok(());
        }
        let runtime_gen = async_rt::current_generation();
        let mut timers = lock(&node.pool.timers);
        if timers.sealed {
            return Ok(());
        }
        let Ok(key) = timers.insert(node, deadline) else {
            drop(timers);
            drop(state);
            return Err(errors::memory_error(py));
        };
        if timers.covers(deadline, runtime_gen) {
            state.timer = Some(key);
            return Ok(());
        }
        drop(timers);
        let task = TimerTask {
            pool: Arc::downgrade(&node.pool),
            id: key.1,
        };
        let failure = TimerTask {
            pool: task.pool.clone(),
            id: key.1,
        };
        let result = runtime.spawn(
            async_rt::ownership(None),
            task.run(deadline, Arc::downgrade(node)),
            |()| (),
            move || failure.drain(true),
        );
        let abort = match result {
            Ok(abort) => abort,
            Err(error) => {
                node.pool.disarm(key);
                drop(state);
                return Err(error.into());
            }
        };
        let mut timers = lock(&node.pool.timers);
        // A shutdown can drop an unpolled task before its handle is published.
        if !async_rt::open() || runtime_gen != async_rt::current_generation() {
            drop(timers);
            node.pool.disarm(key);
            drop(state);
            abort.abort();
            return Err(async_rt::Unavailable::Closed.into());
        }
        let retired = if timers
            .slots
            .get(key.0)
            .is_none_or(|s| s.key.1 != key.1 || s.position == usize::MAX)
            || timers.covers(deadline, runtime_gen)
        {
            Some(abort)
        } else {
            timers
                .armed
                .replace(ArmedTimer {
                    deadline,
                    abort,
                    id: key.1,
                    runtime_gen,
                })
                .map(|old| old.abort)
        };
        state.timer = Some(key);
        drop(timers);
        drop(state);
        if let Some(abort) = retired {
            abort.abort();
        }
        Ok(())
    }
    fn deliver(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let node = &self.node;
        node.owner.get().check(py)?;
        let (ticket, grant) = {
            let mut state = lock(&node.state);
            if !state.notified {
                drop(state);
                return Err(inactive(py));
            }
            (
                state.ticket.take(),
                std::mem::replace(&mut state.outcome, QueueOutcome::Finished),
            )
        };
        match grant {
            QueueOutcome::TimedOut => return Err(errors::timeout(py, TimeoutKind::PoolAcquire)),
            QueueOutcome::Fault => return Err(async_rt::internal(py)),
            _ => {}
        }
        let (Some(ticket), QueueOutcome::Granted(grant)) = (ticket, grant) else {
            return Err(inactive(py));
        };
        let result = node
            .pool
            .turn(|turn| turn.claim(ticket, grant, Instant::now()));
        match result.grant {
            Grant::Opened => Ok(py.None()),
            Grant::Retry => Ok(py_util::bool_obj(py, false)?.into_any().unbind()),
            Grant::Failed(error) => Err(error.restore(py)),
            Grant::Closed => Err(closed(py)),
            grant => Request::wrap(py, node.pool.clone(), node.start, grant),
        }
    }
}

/// A bounded pool of asynchronous MySQL connections bound to one event loop.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct AsyncPool {
    shared: Arc<Shared>,
}
impl Drop for AsyncPool {
    fn drop(&mut self) {
        let warn_unclosed = lock(&self.shared.core).warn_on_drop();
        // Queue nodes may outlive the Python pool. Release its owner edge
        // when the pool can no longer expose it to cyclic GC.
        self.__clear__();
        if warn_unclosed {
            warn(c"unclosed AsyncPool");
        }
    }
}
#[pymethods]
impl AsyncPool {
    #[new]
    #[pyo3(signature=(options,/,*,min_size=Argument::default(),max_size=Argument::default(),acquire_timeout=Argument::default(),max_idle_time=Argument::default(),max_lifetime=Argument::default(),max_waiting=Argument::default()),text_signature="(options, /, *, min_size=1, max_size=10, acquire_timeout=30, max_idle_time=600, max_lifetime=3600, max_waiting=1000)")]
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
        let core = pool::Pool::new(config, id())
            .map_err(|msg| errors::builtin_message::<PyValueError>(py, msg))?;
        Ok(Self {
            shared: Arc::new(Shared {
                options: options.unbind(),
                config,
                core: Mutex::new(core),
                timers: Mutex::default(),
                notices: Mutex::default(),
                owner: Mutex::default(),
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
    /// Return an immutable local snapshot.
    fn stats(&self) -> PoolStats {
        PoolStats(self.shared.snapshot().1)
    }
    fn __repr__(&self) -> &'static str {
        if self.closed() {
            "AsyncPool(closed=True)"
        } else {
            "AsyncPool(closed=False)"
        }
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "AsyncPool objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.shared.options)?;
        // QueueWait owns each live Node. Its weak sender is not another edge.
        for value in lock(&self.shared.core).retained_values() {
            match value {
                Ok(conn) => visit.call(&conn.connection)?,
                Err(OpenError::Saved(owner)) => visit.call(owner)?,
                Err(OpenError::CaptureFailed | OpenError::OutOfMemory) => {}
            }
        }
        if let Some((_, owner)) = &*lock(&self.shared.owner) {
            visit.call(owner)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        drop(self.shared.turn(|turn| turn.close()));
        self.shared.seal_timers();
        let owner = lock(&self.shared.owner).take();
        drop(owner);
    }
    /// Warm the minimum size concurrently.
    fn open<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        PoolFlow::start(slf, PoolPhase::Open(false), None)
    }
    /// Warm the pool and return it on its owning loop.
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        PoolFlow::start(slf, PoolPhase::Open(true), None)
    }
    /// Seal the pool and close all idle sessions.
    fn close<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        PoolFlow::start(slf, PoolPhase::Close, None)
    }
    /// Close the pool and preserve the primary exception.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        traceback: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = (typ, traceback);
        PoolFlow::start(slf, PoolPhase::Close, Some(value))
    }
    /// Return a single-use awaitable and asynchronous context manager.
    fn acquire(slf: &Bound<'_, Self>) -> PyResult<Acquire> {
        Ok(Acquire::new(slf.clone().into_any().unbind()))
    }
    #[cfg(any(test, feature = "internal-probes"))]
    fn _start(&self, py: Python<'_>, opening: bool) -> PyResult<Py<PyAny>> {
        self.start(py, opening)
    }
    #[cfg(all(test, feature = "internal-probes"))]
    fn _seal(&self, py: Python<'_>) -> PyResult<(u64, Py<pyo3::types::PyTuple>)> {
        self.seal(py)
    }
    /// Borrow an AsyncConnection inside a single-use managed transaction.
    fn transaction(slf: &Bound<'_, Self>) -> PyResult<PoolTransaction> {
        Ok(PoolTransaction {
            pool: slf.clone().unbind(),
            used: AtomicBool::default(),
            active: Mutex::default(),
        })
    }
}
fn timing(py: Python<'_>, pool: &Shared, start: Instant) -> PyResult<Timing> {
    let mut bytes = [0; 4];
    getrandom::fill(&mut bytes)
        .map_err(|_| errors::internal_state(py, "Cannot sample connection lifetime"))?;
    Ok(Timing::new(
        start,
        pool.config.max_lifetime,
        u32::from_ne_bytes(bytes),
    ))
}
enum WarmWork {
    Dial(async_bridge::PendingDial),
    Initialize(std::sync::Weak<Registration>),
}

struct Reservation {
    work: Option<WarmWork>,
    dial: pool::Dial,
    socket: Arc<AtomicBool>,
    timing: Timing,
}
#[pyclass(frozen)]
struct Warmup {
    owner: Mutex<Option<Py<BoundLoop>>>,
    opening: Arc<Opening>,
}
struct Opening {
    pool: Arc<Shared>,
    round: Mutex<Option<pool::Opening>>,
    failed: AtomicBool,
    dials: Mutex<Vec<Option<Reservation>>>,
}
impl Drop for Warmup {
    fn drop(&mut self) {
        self.stop(true);
    }
}
impl Warmup {
    fn checked_owner(&self, py: Python<'_>) -> PyResult<Py<BoundLoop>> {
        let owner = lock(&self.owner).as_ref().map(|owner| owner.clone_ref(py));
        let owner = owner.ok_or_else(|| inactive(py))?;
        owner.get().check(py)?;
        Ok(owner)
    }
}
#[pymethods]
impl Warmup {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&*lock(&self.owner))
    }
    fn __clear__(&self) {
        self.stop(true);
        let owner = lock(&self.owner).take();
        drop(owner);
    }
    fn reserve(&self, py: Python<'_>) -> PyResult<Option<(usize, Operation)>> {
        let bound = self.checked_owner(py)?;
        let timing = timing(py, &self.opening.pool, Instant::now())?;
        let round = lock(&self.opening.round);
        let Some(owner) = round.as_ref() else {
            drop(round);
            return Err(inactive(py));
        };
        let mut dials = lock(&self.opening.dials);
        if dials.try_reserve(1).is_err() {
            drop(dials);
            drop(round);
            return Err(errors::memory_error(py));
        }
        // Reserving a dial cannot enqueue wakeups. A general dispatch here
        // could post a pending notification while both warmup locks are held.
        let (dial, inherited) = {
            let mut core = lock(&self.opening.pool.core);
            let (mut turn, inherited) = core.enter(id());
            (turn.warm_parallel(owner), inherited)
        };
        let Some(dial) = dial else {
            drop(dials);
            drop(round);
            drop(inherited);
            return Ok(None);
        };
        let socket = Arc::default();
        let index = dials.len();
        dials.push(Some(Reservation {
            work: None,
            dial,
            socket: Arc::clone(&socket),
            timing,
        }));
        drop(dials);
        drop(round);
        drop(inherited);
        let operation = async_connection::dial(
            py,
            bound,
            &self.opening.pool.options.get().config,
            None,
            Some(socket),
            None,
        )?;
        operation.on_abandon(Arc::downgrade(&self.opening) as _);
        self.opening
            .track(py, index, WarmWork::Dial(operation.pending_dial()))?;
        Ok(Some((index, operation)))
    }
    fn connected(&self, py: Python<'_>, index: usize, connection: Conn) -> PyResult<()> {
        self.checked_owner(py)?;
        let reservation = lock(&self.opening.dials)
            .get_mut(index)
            .and_then(Option::take);
        let reservation = reservation.ok_or_else(|| inactive(py))?;
        let mut timing = reservation.timing;
        timing.last_used = Instant::now();
        let entry = Entry {
            value: PooledConn::new(connection),
            timing,
        };
        // Close can win while several dials are still running. Settle every
        // late success independently and let finish report the terminal state.
        drop(
            self.opening
                .pool
                .turn(|turn| turn.connect_succeeded(reservation.dial, entry)),
        );
        Ok(())
    }
    fn failed(&self, py: Python<'_>, index: usize, value: &Bound<'_, PyAny>) {
        // The group cancels siblings before the owner receives this error.
        // Preserve the cause even if close has already sealed this generation.
        self.opening.failed.store(true, SeqCst);
        let Some(reservation) = lock(&self.opening.dials)
            .get_mut(index)
            .and_then(Option::take)
        else {
            return;
        };
        let failure = Failure::Error(OpenError::capture(py, &PyErr::from_value(value.clone())));
        drop(self.opening.pool.turn(|turn| {
            turn.connect_failed_with(reservation.dial, &failure, |error| error.clone_ref(py))
        }));
    }
    fn finish(&self, py: Python<'_>) -> PyResult<()> {
        self.checked_owner(py)?;
        let owner = lock(&self.opening.round).take();
        let owner = owner.ok_or_else(|| inactive(py))?;
        let expired = self
            .opening
            .pool
            .turn(|turn| turn.finish_open(&owner, Instant::now()));
        expired.map(drop).ok_or_else(|| closed(py))
    }
    fn stop(&self, cancelled: bool) {
        self.opening.stop(cancelled);
    }
}
impl Settlement for Opening {
    fn abandon(&self, session: Option<&Registration>) {
        // Each init_sql command owns a distinct, unpublished session.
        if let Some(session) = session {
            session.retire();
        }
        self.stop(true);
    }
}
impl Opening {
    fn track(&self, py: Python<'_>, index: usize, work: WarmWork) -> PyResult<()> {
        let mut dials = lock(&self.dials);
        let Some(reservation) = dials.get_mut(index).and_then(Option::as_mut) else {
            drop(dials);
            return Err(inactive(py));
        };
        reservation.work = Some(work);
        Ok(())
    }
    fn stop(&self, cancelled: bool) {
        let Some(owner) = lock(&self.round).take() else {
            return;
        };
        let cancelled = cancelled && !self.failed.load(SeqCst);
        let reservations = std::mem::take(&mut *lock(&self.dials));
        // Detach the round before cancellation can re-enter pool dispatch.
        // A delivered dial moves to a registration covering every init_sql unit.
        let mut destroyed = 0;
        for reservation in reservations.into_iter().flatten() {
            match reservation.work {
                Some(WarmWork::Dial(job)) => job.stop(),
                Some(WarmWork::Initialize(session)) => {
                    if let Some(session) = session.upgrade() {
                        session.retire();
                    }
                }
                None => {}
            }
            destroyed += usize::from(reservation.socket.load(SeqCst));
        }
        let partial = self.pool.turn(|turn| {
            if cancelled {
                turn.cancel_parallel_open(owner, destroyed)
            } else {
                turn.fail_parallel_open(owner, destroyed)
            }
        });
        drop(partial);
    }
}

struct BorrowTicket {
    pool: Arc<Shared>,
    grant: Mutex<Option<Transfer>>,
    dialing: Mutex<Option<(Timing, Arc<AtomicBool>)>>,
}
impl Settlement for BorrowTicket {
    fn cancel_pending(&self, session: Option<&Registration>) {
        // A probe that never sent COM_PING may have restored its candidate.
        // A dial in init_sql still owns an unpublished session to retire.
        if matches!(*lock(&self.grant), Some(Grant::Candidate(..))) {
            self.fail(true, false, None);
        } else {
            self.abandon(session);
        }
    }
    fn abandon(&self, session: Option<&Registration>) {
        self.fail(true, false, session);
    }
}
impl BorrowTicket {
    fn fail(&self, cancelled: bool, timeout: bool, abandoned: Option<&Registration>) {
        let grant = lock(&self.grant).take();
        let Some(grant) = grant else {
            return;
        };
        if let Some(session) = abandoned {
            session.retire();
        }
        let dialing = lock(&self.dialing).take();
        let unclaimed = match &grant {
            Grant::Connect(_) => dialing
                .as_ref()
                .is_none_or(|(_, socket)| cancelled && !socket.load(SeqCst)),
            Grant::Candidate(_, entry, probe) => {
                (cancelled || timeout)
                    && abandoned.is_none()
                    && matches!(Request::reusable(entry, *probe), Ok(true))
            }
            _ => false,
        };
        match grant {
            grant if unclaimed => {
                drop(self.pool.turn(|turn| {
                    let now = Instant::now();
                    if cancelled {
                        turn.cancel_unclaimed(grant, now)
                    } else {
                        turn.relay_unclaimed(grant, now)
                    }
                }));
            }
            Grant::Connect(dial) => {
                self.pool.turn(|turn| turn.fail_demand(dial, cancelled));
            }
            Grant::Candidate(slot, entry, _) => {
                drop(entry);
                self.pool.release(
                    slot,
                    if cancelled {
                        Return::Cancelled
                    } else {
                        Return::Discard
                    },
                );
            }
            _ => {}
        }
        if timeout {
            self.pool.turn(|turn| turn.timeout(turn.epoch()));
        }
    }
}
#[pyclass(frozen)]
struct Request {
    ticket: Arc<BorrowTicket>,
    probe_slot: Mutex<Option<Arc<sqlaero_core::session::shared::SharedOperationSlot>>>,
    budget: IoBudget,
}
impl Request {
    fn wrap(
        py: Python<'_>,
        pool: Arc<Shared>,
        start: Instant,
        grant: Transfer,
    ) -> PyResult<Py<PyAny>> {
        let budget = IoBudget::starting_at(
            start,
            TimeoutKind::PoolAcquire,
            pool.config.acquire_timeout,
            None,
            None,
        );
        Ok(crate::py_util::py_new(
            py,
            Self {
                ticket: Arc::new(BorrowTicket {
                    pool,
                    grant: Mutex::new(Some(grant)),
                    dialing: Mutex::default(),
                }),
                probe_slot: Mutex::default(),
                budget,
            },
        )?
        .into_any())
    }
    fn store_grant(&self, grant: Transfer) {
        let previous = lock(&self.ticket.grant).replace(grant);
        drop(previous);
    }
    fn reusable(
        entry: &Entry<PooledConn>,
        probe: bool,
    ) -> Result<bool, sqlaero_core::session::shared::AccessError> {
        use sqlaero_core::session::shared::AccessError;
        let native = &entry.value.connection.get().native;
        if !probe {
            return Ok(!native.is_closed());
        }
        match native.observe_command() {
            Ok(()) => Ok(true),
            Err(AccessError::Closed) => Ok(false),
            Err(error) => Err(error),
        }
    }
    fn publish(
        &self,
        py: Python<'_>,
        slot: Slot,
        entry: Entry<PooledConn>,
        probe: bool,
    ) -> PyResult<Option<Conn>> {
        match Self::reusable(&entry, probe) {
            Ok(true) => {}
            Ok(false) => {
                self.store_grant(Grant::Candidate(slot, entry, probe));
                self.replace(py)?;
                return Ok(None);
            }
            Err(error) => {
                drop(entry);
                self.ticket.pool.release(slot, Return::Discard);
                return Err(errors::access(py, error));
            }
        }
        if let Err(kind) = self.budget.check() {
            self.store_grant(Grant::Candidate(slot, entry, false));
            return Err(errors::timeout(py, kind));
        }
        match self
            .ticket
            .pool
            .turn(|turn| turn.publish(slot, entry.timing, Instant::now()))
        {
            pool::Publication::Delivered(slot) => {
                *lock(entry.value.connection.get().checkout()) = Some(Checkout {
                    pool: self.ticket.pool.clone(),
                    slot,
                    timing: entry.timing,
                });
                Ok(Some(entry.value.deliver(py)))
            }
            pool::Publication::Replace(dial) => {
                drop(entry);
                self.store_grant(Grant::Connect(dial));
                Ok(None)
            }
            pool::Publication::Closed(slot) => {
                drop(entry);
                self.ticket.pool.release(slot, Return::Discard);
                Err(closed(py))
            }
        }
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        self.__clear__();
    }
}
#[pymethods]
impl Request {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Some(grant) = &*lock(&self.ticket.grant) {
            visit_grant(&visit, grant)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        let grant = lock(&self.ticket.grant).take();
        match grant {
            Some(Grant::Candidate(slot, entry, probe))
                if !matches!(Self::reusable(&entry, probe), Ok(true)) =>
            {
                drop(entry);
                self.ticket.pool.release(slot, Return::Discard);
            }
            Some(grant) => drop(
                self.ticket
                    .pool
                    .turn(|turn| turn.relay_unclaimed(grant, Instant::now())),
            ),
            None => {}
        }
    }
    // The loop may stall between preparing an operation and starting it.
    fn check_start(&self, py: Python<'_>) -> PyResult<()> {
        if let Err(kind) = self.budget.check() {
            lock(&self.ticket.dialing).take();
            return Err(errors::timeout(py, kind));
        }
        Ok(())
    }
    fn probe(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        crate::control::check(py, &self.budget)?;
        let conn = match &*lock(&self.ticket.grant) {
            Some(Grant::Candidate(_, entry, true)) => entry.value.connection.clone_ref(py),
            _ => return Ok(None),
        };
        conn.get().check(py)?;
        let operation =
            conn.get()
                .prepare(py, Kind::Ping, py.None().bind(py), None, Some(&self.budget))?;
        let Ok(probe) = operation.cast_bound::<Operation>(py) else {
            return Ok(None);
        };
        probe.get().pool_maintenance();
        probe.get().on_abandon(Arc::downgrade(&self.ticket) as _);
        *lock(&self.probe_slot) = probe.get().slot();
        Ok(Some(operation))
    }
    fn replace(&self, py: Python<'_>) -> PyResult<()> {
        if lock(&self.probe_slot)
            .take()
            .is_some_and(|slot| slot.failed())
        {
            return Err(async_rt::internal(py));
        }
        let grant = lock(&self.ticket.grant).take();
        let Some(Grant::Candidate(slot, entry, _)) = grant else {
            return Err(inactive(py));
        };
        drop(entry);
        if let Err(kind) = self.budget.check() {
            // This path owns the candidate. The outer failure sees no grant.
            self.ticket.pool.turn(|turn| turn.timeout(turn.epoch()));
            self.ticket.pool.release(slot, Return::Discard);
            return Err(errors::timeout(py, kind));
        }
        let dial = self
            .ticket
            .pool
            .turn(|turn| turn.probe_failed(slot))
            .ok_or_else(|| closed(py))?;
        self.store_grant(Grant::Connect(dial));
        Ok(())
    }
    fn dial(&self, py: Python<'_>) -> PyResult<Option<Operation>> {
        if matches!(*lock(&self.ticket.grant), Some(Grant::Connect(_))) {
            let owner = self.ticket.pool.bind(py)?;
            crate::control::check(py, &self.budget)?;
            let socket = Arc::new(AtomicBool::new(false));
            let timing = timing(py, &self.ticket.pool, Instant::now())?;
            let operation = async_connection::dial(
                py,
                owner,
                &self.ticket.pool.options.get().config,
                None,
                Some(socket.clone()),
                Some(&self.budget),
            )?;
            *lock(&self.ticket.dialing) = Some((timing, socket));
            operation.on_abandon(Arc::downgrade(&self.ticket) as _);
            return Ok(Some(operation));
        }
        Ok(None)
    }
    fn failed(&self, cancelled: bool, error: &Bound<'_, PyAny>) {
        let timeout = !cancelled && crate::pool::acquire_deadline(error);
        self.ticket.fail(cancelled, timeout, None);
    }
    #[pyo3(signature=(connection=None))]
    fn deliver(&self, py: Python<'_>, connection: Option<Conn>) -> PyResult<Option<Conn>> {
        self.ticket.pool.bind(py)?;
        py.check_signals()?;
        let entry = connection
            .map(|value| -> PyResult<_> {
                let dialing = lock(&self.ticket.dialing).take();
                let (timing, _) = dialing.ok_or_else(|| inactive(py))?;
                Ok(Entry {
                    value: PooledConn::new(value),
                    timing,
                })
            })
            .transpose()?;
        let grant = lock(&self.ticket.grant).take();
        match (grant, entry) {
            (Some(Grant::Connect(dial)), Some(entry)) => {
                match self
                    .ticket
                    .pool
                    .turn(|turn| turn.connect_succeeded(dial, entry))
                {
                    Ok(Some((slot, entry))) => self.publish(py, slot, entry, false),
                    Ok(None) => Err(inactive(py)),
                    Err(late) => {
                        drop(late);
                        Err(closed(py))
                    }
                }
            }
            (Some(Grant::Candidate(slot, entry, probe)), None) => {
                self.publish(py, slot, entry, probe)
            }
            (Some(grant), _) => {
                drop(
                    self.ticket
                        .pool
                        .turn(|turn| turn.relay_unclaimed(grant, Instant::now())),
                );
                Err(inactive(py))
            }
            _ => Err(inactive(py)),
        }
    }
}

pub(crate) struct Checkout {
    pool: Arc<Shared>,
    slot: Slot,
    timing: Timing,
}
impl Checkout {
    pub(crate) fn discard(self, cancelled: bool) {
        self.pool.release(
            self.slot,
            if cancelled {
                Return::Cancelled
            } else {
                Return::Discard
            },
        );
    }
    fn give_back(self, py: Python<'_>, value: Conn, reset: bool) {
        self.pool.return_slot(
            Some(py),
            self.slot,
            Return::Idle(
                Entry {
                    value: PooledConn::new(value),
                    timing: self.timing,
                },
                reset,
            ),
        );
    }
}
#[pyclass(frozen)]
pub(crate) struct Cleanup {
    checkout: Arc<Mutex<Option<Checkout>>>,
    operation: Mutex<Option<Py<PyAny>>>,
    rollback: Mutex<Option<Conn>>,
}
impl Settlement for Mutex<Option<Checkout>> {
    fn abandon(&self, session: Option<&Registration>) {
        let ticket = lock(self).take();
        if let Some(ticket) = ticket {
            if let Some(session) = session {
                session.retire();
            }
            ticket.discard(true);
        }
    }
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        self.discard(false);
    }
}
#[pymethods]
impl Cleanup {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&*lock(&self.operation))?;
        visit.call(&*lock(&self.rollback))
    }
    fn __clear__(&self) {
        self.discard(false);
        let old = lock(&self.operation).take();
        let rollback = lock(&self.rollback).take();
        drop((old, rollback));
    }
    fn start(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let operation = lock(&self.operation).take();
        operation.ok_or_else(|| inactive(py))
    }
    fn finish(&self, py: Python<'_>, connection: Option<Conn>) -> PyResult<()> {
        let conn = connection
            .or_else(|| lock(&self.rollback).as_ref().map(|c| c.clone_ref(py)))
            .ok_or_else(|| inactive(py))?;
        conn.get().check(py)?;
        let checkout = lock(&self.checkout).take();
        checkout
            .ok_or_else(|| inactive(py))?
            .give_back(py, conn, true);
        Ok(())
    }
    fn failed(&self, cancelled: bool) {
        self.discard(cancelled);
    }
}
impl Cleanup {
    fn discard(&self, cancelled: bool) {
        let ticket = lock(&self.checkout).take();
        if let Some(ticket) = ticket {
            let rollback = lock(&self.rollback).take();
            if let Some(conn) = rollback {
                conn.get().retire();
            }
            ticket.discard(cancelled);
        }
    }
}
impl AsyncConnection {
    pub(crate) fn leak(&self) {
        let ticket = lock(self.checkout()).take();
        if let Some(ticket) = ticket
            && !self.inherited()
        {
            ticket.pool.release(ticket.slot, Return::Leak);
            warn(c"unreturned pooled AsyncConnection");
        }
    }
    pub(crate) fn abandon(&self, cancelled: bool) {
        let ticket = lock(self.checkout()).take();
        if let Some(ticket) = ticket
            && !self.inherited()
        {
            if cancelled {
                self.retire();
                ticket.discard(true);
                return;
            }
            self.discard_on_finish(ticket);
        }
    }
    pub(crate) fn pool_return(
        &self,
        py: Python<'_>,
        cancelled: bool,
        entering_transaction: bool,
    ) -> PyResult<Option<Cleanup>> {
        self.check(py)?;
        self.check_entry(py)?;
        if lock(self.checkout()).is_none() {
            return Ok(None);
        }
        if self.native.is_closed() {
            self.abandon(cancelled);
            return Ok(None);
        }
        self.reattach(py)?;
        let lease = match self.native.try_close_command() {
            Ok(lease) => lease,
            Err(sqlaero_core::session::shared::AccessError::Poisoned) => {
                self.abandon(cancelled);
                return Err(errors::internal_state(py, "Pool checkout is poisoned"));
            }
            Err(_) if cancelled => {
                self.abandon(true);
                return Ok(None);
            }
            Err(error) => return Err(errors::access(py, error)),
        };
        self.check_entry(py)?;
        let Some(ticket) = lock(self.checkout()).take() else {
            return Ok(None);
        };
        let pool_open = ticket.pool.snapshot().0 == State::Open;
        let facts = match self.facts(py) {
            Ok(facts) => facts,
            Err(error) => {
                drop(lease);
                self.retire();
                ticket.discard(cancelled);
                return Err(error);
            }
        };
        let plan = facts.return_plan(
            self.scheduled.load(SeqCst),
            lease.has_owned_response(),
            true,
            pool_open,
        );
        drop(facts);
        if matches!(plan, ReturnPlan::Discard)
            || cancelled && !matches!(plan, ReturnPlan::ReuseClean)
        {
            drop(lease);
            self.retire();
            ticket.discard(cancelled);
            return Ok(None);
        }
        let mut entry = match lease.take_physical() {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                ticket.discard(cancelled);
                return Ok(None);
            }
            Err(error) => {
                ticket.discard(cancelled);
                return Err(errors::wire(py, error));
            }
        };
        let result: PyResult<_> = (|| {
            entry.timing = ticket.timing;
            let config = &ticket.pool.options.get().config;
            let input = config.inputs();
            let t = input.timeouts;
            let budget = IoBudget::new(TimeoutKind::Connect, t.connect, t.read, t.write);
            let owner = self.owner.clone_ref(py);
            if matches!(plan, ReturnPlan::Reset) {
                let setup = Initialize::reset(
                    entry.value,
                    connection::init_options(py, input)?,
                    input.database.as_deref().map(str::as_bytes),
                    budget,
                )
                .map_err(|e| errors::initialize(py, e))?;
                let operation = Operation::session(
                    owner,
                    Job::Reset(
                        config.clone(),
                        py_util::boxed(py, setup)?,
                        py_util::boxed(py, None)?,
                    ),
                    None,
                    Arc::default(),
                );
                return Ok((
                    Some(crate::py_util::py_new(py, operation)?.into_any()),
                    None,
                ));
            }
            let conn = Self::from_physical(py, owner, config, entry)?;
            if matches!(plan, ReturnPlan::Rollback) {
                let operation = conn.get().prepare(
                    py,
                    Kind::Rollback,
                    py.None().bind(py),
                    None,
                    Some(&budget),
                )?;
                return Ok((Some(operation), Some(conn)));
            }
            Ok((None, Some(conn)))
        })();
        match result {
            Ok((None, Some(conn))) => {
                // A cancelled entry is a pool operation even when BEGIN never
                // reached the wire. Discarded checkouts already count via Return::Cancelled.
                if cancelled && entering_transaction {
                    ticket.pool.turn(|turn| turn.cancel(turn.epoch()));
                }
                ticket.give_back(py, conn, false);
                Ok(None)
            }
            Ok((operation, rollback)) => Ok(Some(Cleanup {
                checkout: Arc::new(Mutex::new(Some(ticket))),
                operation: Mutex::new(operation),
                rollback: Mutex::new(rollback),
            })),
            Err(error) => {
                self.retire();
                ticket.discard(cancelled);
                Err(error)
            }
        }
    }
}

/// Single-use transaction that returns its checkout to the pool on exit.
#[pyclass(frozen, name = "_AsyncPoolTransaction", module = "sqlaero._sqlaero")]
pub(crate) struct PoolTransaction {
    pool: Py<AsyncPool>,
    used: AtomicBool,
    active: Mutex<Option<(Conn, Py<Transaction>)>>,
}
#[pymethods]
impl PoolTransaction {
    /// Check out a connection and begin its managed transaction.
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        PoolTransactionFlow::start(slf, None)
    }
    /// Finish the transaction and return the checkout, preserving the primary exception.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        traceback: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = (typ, traceback);
        PoolTransactionFlow::start(slf, Some(value))
    }
    #[cfg(feature = "internal-probes")]
    fn _revoke(&self, py: Python<'_>, cancelled: bool) -> PyResult<()> {
        let scope = lock(&self.active)
            .as_ref()
            .map(|(_, scope)| scope.clone_ref(py));
        scope.ok_or_else(|| inactive(py))?.get().revoke(cancelled);
        Ok(())
    }
    fn __repr__(&self) -> &'static str {
        "_AsyncPoolTransaction()"
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "_AsyncPoolTransaction objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.pool)?;
        if let Some((conn, scope)) = &*lock(&self.active) {
            visit.call(conn)?;
            visit.call(scope)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        let active = lock(&self.active).take();
        if let Some((conn, _)) = active {
            conn.get().abandon(false);
        }
    }
}

impl AsyncPool {
    fn start(&self, py: Python<'_>, opening: bool) -> PyResult<Py<PyAny>> {
        let pool = &self.shared;
        let owner = pool.bind(py)?;
        let start = Instant::now();
        // Immediate checkout and idempotent open never need a notification.
        let mut receiver = None;
        let make_node = || {
            Arc::new(Node {
                pool: pool.clone(),
                owner: owner.clone_ref(py),
                pid: id(),
                start,
                state: Mutex::default(),
                next_notice: Mutex::default(),
            })
        };
        let wait = if opening {
            let (epoch, first) = pool.turn(|turn| (turn.epoch(), turn.try_open()));
            let choice = if let Some(choice) = first.map_err(|_| errors::memory_error(py))? {
                choice
            } else {
                let node = make_node();
                let choice = pool
                    .turn(|turn| {
                        if turn.epoch() != epoch {
                            return Ok(Open::Closed);
                        }
                        turn.begin_open(Instant::now(), || Arc::downgrade(&node))
                    })
                    .map_err(|_| errors::memory_error(py))?;
                receiver = Some(node);
                choice
            };
            match choice {
                Open::RejectWaitLimit => return Err(crate::pool::wait_limit(py)),
                Open::Ready => return Ok(py.None()),
                Open::Closed => return Err(closed(py)),
                Open::Start(ticket) => {
                    return Ok(crate::py_util::py_new(
                        py,
                        Warmup {
                            owner: Mutex::new(Some(owner)),
                            opening: Arc::new(Opening {
                                pool: pool.clone(),
                                round: Mutex::new(Some(ticket)),
                                failed: AtomicBool::new(false),
                                dials: Mutex::default(),
                            }),
                        },
                    )?
                    .into_any());
                }
                Open::Pending(ticket) => (ticket, None),
            }
        } else {
            let mut expired = Vec::new();
            let (epoch, first) =
                pool.turn(|turn| (turn.epoch(), turn.try_acquire(start, &mut expired)));
            let choice = if let Some(choice) = first.map_err(|_| errors::memory_error(py))? {
                choice
            } else {
                let node = make_node();
                let choice = pool
                    .turn(|turn| {
                        if turn.epoch() != epoch {
                            return Some(Ok(pool::Acquire::Closed));
                        }
                        let now = Instant::now();
                        if pool
                            .config
                            .acquire_timeout
                            .is_some_and(|limit| now.duration_since(start) >= limit)
                        {
                            turn.timeout(epoch);
                            return None;
                        }
                        Some(turn.acquire_with(now, &mut expired, || Arc::downgrade(&node)))
                    })
                    .ok_or_else(|| errors::timeout(py, TimeoutKind::PoolAcquire))?
                    .map_err(|_| errors::memory_error(py))?;
                receiver = Some(node);
                choice
            };
            match choice {
                pool::Acquire::Wait(ticket) => (ticket, pool.config.acquire_timeout),
                pool::Acquire::Candidate(slot, entry, ping) => {
                    return Request::wrap(
                        py,
                        pool.clone(),
                        start,
                        Grant::Candidate(slot, entry, ping),
                    );
                }
                pool::Acquire::Connect(dial) => {
                    return Request::wrap(py, pool.clone(), start, Grant::Connect(dial));
                }
                pool::Acquire::Closed => return Err(closed(py)),
                pool::Acquire::RejectWaitLimit => return Err(crate::pool::wait_limit(py)),
            }
        };
        let node = receiver.ok_or_else(|| errors::internal_state(py, "Missing pool waiter"))?;
        lock(&node.state).ticket = Some(wait.0);
        async_bridge::register_active(py, &node).inspect_err(|_| node.cancel())?;
        Ok(crate::py_util::py_new(
            py,
            QueueWait {
                node,
                timeout: wait.1,
            },
        )?
        .into_any())
    }
    fn seal(&self, py: Python<'_>) -> PyResult<(u64, Py<pyo3::types::PyTuple>)> {
        self.shared.bind(py)?;
        let (epoch, idle) = self.shared.turn(|turn| (turn.epoch(), turn.close()));
        self.shared.seal_timers();
        let values = py_util::tuple_from_values(
            py,
            idle.into_iter()
                .map(|entry| Ok(entry.value.deliver(py).into_bound(py).into_any())),
        )?;
        Ok((epoch, values.unbind()))
    }
    fn cancel_close(&self, epoch: u64) {
        self.shared.turn(|turn| turn.cancel(epoch));
    }
}

#[derive(Clone, Copy)]
enum PoolPhase {
    Open(bool),
    Opening(bool),
    Waiting(bool),
    Close,
    Closing(u64),
}
struct PoolFlow {
    pool: Py<AsyncPool>,
    phase: PoolPhase,
    primary: Option<Py<PyAny>>,
    round: Option<Py<Warmup>>,
    idle: Option<Py<pyo3::types::PyTuple>>,
    results: Option<Py<pyo3::types::PyList>>,
}
async_bridge::stepper!(PoolStep, PoolFlow, pool, primary, round, idle, results);
pub(crate) fn internal(error: &Bound<'_, PyAny>) -> bool {
    let Ok(native) = error.extract::<PyRef<'_, errors::SQLAeroError>>() else {
        return false;
    };
    matches!(native.code(), Some(py_util::SignedInteger::Small(code))
        if *code == ClientErrorCode::InternalState as i128)
}
impl PoolFlow {
    fn start<'py>(
        pool: &Bound<'py, AsyncPool>,
        phase: PoolPhase,
        value: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self {
            pool: pool.clone().unbind(),
            phase,
            primary: value.filter(|v| !v.is_none()).map(|v| v.clone().unbind()),
            round: None,
            idle: None,
            results: None,
        }
        .drive(pool.py())
        .inspect_err(|_| {
            if value.is_some() && pool.get().shared.bind(pool.py()).is_ok() {
                drop(pool.get().shared.turn(|turn| turn.close()));
            }
        })
    }
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        let pool = self.pool.get();
        let result = (|| {
            if let Some(error) = error {
                return Err(error);
            }
            let entering = match self.phase {
                PoolPhase::Open(entering) | PoolPhase::Waiting(entering) => {
                    if matches!(self.phase, PoolPhase::Open(_))
                        || reply.is(&py_util::bool_obj(py, false)?)
                    {
                        let item = pool.start(py, true)?;
                        if item.bind(py).is_instance_of::<QueueWait>() {
                            self.phase = PoolPhase::Waiting(entering);
                            return Ok((false, item));
                        }
                        if !item.is_none(py) {
                            let round = item.into_bound(py).cast_into::<Warmup>()?.unbind();
                            self.round = Some(round.clone_ref(py));
                            self.phase = PoolPhase::Opening(entering);
                            let jobs = py_util::list(py, [])?;
                            while let Some((index, operation)) = round.get().reserve(py)? {
                                let job = WarmFlow {
                                    round: round.clone_ref(py),
                                    index,
                                    operation: Some(py_util::py_new(py, operation)?),
                                    initializing: false,
                                };
                                jobs.append(job.into_step(py)?)?;
                            }
                            if !jobs.is_empty() {
                                return async_bridge::wait(
                                    async_bridge::hook(py, b"_group")?.call1((jobs, py.None()))?,
                                );
                            }
                            round.get().finish(py)?;
                        }
                    }
                    entering
                }
                PoolPhase::Opening(entering) => {
                    self.round
                        .as_ref()
                        .ok_or_else(|| inactive(py))?
                        .get()
                        .finish(py)?;
                    entering
                }
                PoolPhase::Close => {
                    let (epoch, idle) = pool.seal(py)?;
                    self.phase = PoolPhase::Closing(epoch);
                    self.idle = Some(idle.clone_ref(py));
                    if !idle.bind(py).is_empty()
                        && !self
                            .primary
                            .as_ref()
                            .is_some_and(|v| async_bridge::cancelled(v.bind(py)))
                    {
                        let timeout = pool
                            .shared
                            .options
                            .get()
                            .config
                            .inputs()
                            .timeouts
                            .connect
                            .map_or(2.0, |d| d.as_secs_f64().min(2.0));
                        let jobs = py_util::tuple_from_values(
                            py,
                            idle.bind(py).iter().map(|c| {
                                async_connection::close_step(c.cast::<AsyncConnection>()?)
                            }),
                        )?;
                        let results = py_util::list(py, [])?;
                        for _ in 0..jobs.len() {
                            results.append(py.None())?;
                        }
                        self.results = Some(results.clone().unbind());
                        return async_bridge::wait(async_bridge::hook(py, b"_group")?.call1((
                            jobs,
                            py_util::float_f64(py, timeout)?,
                            results,
                        ))?);
                    }
                    false
                }
                PoolPhase::Closing(_) => false,
            };
            Ok((
                true,
                if entering {
                    self.pool.clone_ref(py).into_any()
                } else {
                    py.None()
                },
            ))
        })();
        if matches!(result, Ok((false, _))) {
            return result;
        }
        if let Some(idle) = self.idle.take() {
            for conn in idle.bind(py).iter() {
                conn.cast::<AsyncConnection>()?.get().retire();
            }
        }
        if let Err(error) = &result {
            let cancelled = async_bridge::cancelled(error.value(py).as_any());
            if let Some(round) = self.round.take() {
                round.get().stop(cancelled);
            }
            if let PoolPhase::Closing(epoch) = self.phase
                && cancelled
            {
                pool.cancel_close(epoch);
            }
        }
        if matches!(self.phase, PoolPhase::Close | PoolPhase::Closing(_)) {
            return self.finish_close(py, result.err());
        }
        result
    }
    fn finish_close(&self, py: Python<'_>, outer: Option<PyErr>) -> Step {
        let mut primary = self
            .primary
            .as_ref()
            .map(|v| PyErr::from_value(v.bind(py).clone()));
        let mut propagate = false;
        if let Some(error) = outer {
            if let Some(existing) = &primary
                && error.is_instance_of::<PyException>(py)
            {
                errors::additional(py, existing, error, "pool.close");
            } else {
                primary = Some(error);
                propagate = true;
            }
        }
        if let Some(results) = &self.results {
            let results = results.bind(py);
            // Parent control flow wins. Otherwise a child control-flow
            // exception outranks business errors and ordinary close failures.
            let mut selected = None;
            if !propagate
                || primary
                    .as_ref()
                    .is_some_and(|e| e.is_instance_of::<PyException>(py))
            {
                for (index, item) in results.iter().enumerate() {
                    if item.is_none() || item.is_instance_of::<async_bridge::RemoteFailure>() {
                        continue;
                    }
                    if !item.is_instance_of::<PyException>() && !async_bridge::cancelled(&item) {
                        let failure = PyErr::from_value(item);
                        if let Some(previous) = primary.take() {
                            errors::additional(py, &failure, previous, "pool.close");
                        }
                        primary = Some(failure);
                        selected = Some(index);
                        propagate = true;
                        break;
                    }
                    if primary.is_none() && selected.is_none() {
                        selected = Some(index);
                    }
                }
                if primary.is_none()
                    && let Some(index) = selected
                {
                    primary = Some(PyErr::from_value(results.get_item(index)?));
                    propagate = true;
                }
            }
            if let Some(existing) = &primary {
                for (index, item) in results.iter().enumerate() {
                    if selected == Some(index) || item.is_none() {
                        continue;
                    }
                    let value = if let Ok(remote) = item.cast::<async_bridge::RemoteFailure>() {
                        remote.get().0.bind(py).clone()
                    } else {
                        item
                    };
                    errors::additional(py, existing, PyErr::from_value(value), "pool.close");
                }
            }
        }
        if propagate && let Some(error) = primary {
            return Err(error);
        }
        Ok((true, py.None()))
    }
}

struct WarmFlow {
    round: Py<Warmup>,
    index: usize,
    operation: Option<Py<Operation>>,
    initializing: bool,
}
async_bridge::stepper!(@state WarmStep, WarmFlow, round, operation);
impl WarmFlow {
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        if let Some(error) = error {
            if error.is_instance_of::<PyException>(py) {
                self.round
                    .get()
                    .failed(py, self.index, error.value(py).as_any());
            }
            return Err(error);
        }
        // A local setup error also stops the group, but is not a dial error.
        self.resume(py, reply).inspect_err(|error| {
            if error.is_instance_of::<PyException>(py) {
                self.round.get().opening.failed.store(true, SeqCst);
            }
        })
    }
    fn resume(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>) -> Step {
        if let Some(operation) = self.operation.take() {
            return Ok((false, operation.into_any()));
        }
        let conn = reply.cast::<AsyncConnection>()?;
        if !self.initializing {
            self.initializing = true;
            let opening = &self.round.get().opening;
            let session = conn
                .get()
                .owner
                .get()
                .pooled
                .clone()
                .ok_or_else(|| inactive(py))?;
            opening
                .track(py, self.index, WarmWork::Initialize(session))
                .inspect_err(|_| conn.get().retire())?;
            return async_bridge::wait(async_connection::initialize(
                conn,
                Arc::downgrade(opening) as _,
            )?);
        }
        self.round
            .get()
            .connected(py, self.index, conn.clone().unbind())?;
        Ok((true, py.None()))
    }
}

#[derive(Clone, Copy)]
enum BorrowPhase {
    Start,
    Waiting,
    Probe,
    Dial,
    Initialize,
}
struct BorrowFlow {
    pool: Py<AsyncPool>,
    phase: BorrowPhase,
    request: Option<Py<Request>>,
}
async_bridge::stepper!(BorrowStep, BorrowFlow, pool, request);
pub(crate) fn borrow<'py>(pool: &Bound<'py, AsyncPool>) -> PyResult<Bound<'py, PyAny>> {
    BorrowFlow {
        pool: pool.clone().unbind(),
        phase: BorrowPhase::Start,
        request: None,
    }
    .drive(pool.py())
}
impl BorrowFlow {
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        let result = self.resume(py, reply, error);
        if let Err(error) = &result
            && let Some(request) = &self.request
        {
            let value = error.value(py).as_any();
            request.get().failed(async_bridge::cancelled(value), value);
        }
        result
    }
    fn resume(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        if let Some(error) = error {
            return Err(error);
        }
        if matches!(self.phase, BorrowPhase::Start | BorrowPhase::Waiting) {
            let item = if matches!(self.phase, BorrowPhase::Start) {
                self.pool.get().start(py, false)?
            } else {
                reply.clone().unbind()
            };
            if item.bind(py).is_instance_of::<QueueWait>() {
                self.phase = BorrowPhase::Waiting;
                return Ok((false, item));
            }
            self.request = Some(item.into_bound(py).cast_into::<Request>()?.unbind());
        }
        let owner = self.request.as_ref().ok_or_else(|| inactive(py))?;
        let request = owner.get();
        let mut connected = None;
        match self.phase {
            BorrowPhase::Start | BorrowPhase::Waiting => match request.probe(py) {
                Ok(Some(probe)) => {
                    self.phase = BorrowPhase::Probe;
                    return async_bridge::wait(
                        async_bridge::hook(py, b"_run")?.call1((probe, owner.bind(py)))?,
                    );
                }
                Ok(None) => {}
                Err(error) => return Err(error),
            },
            BorrowPhase::Probe => {
                if reply.is_instance_of::<async_bridge::RemoteFailure>() || !reply.is_truthy()? {
                    request.replace(py)?;
                }
            }
            BorrowPhase::Dial => {
                self.phase = BorrowPhase::Initialize;
                return async_bridge::wait(async_connection::initialize(
                    reply.cast::<AsyncConnection>()?,
                    Arc::downgrade(&request.ticket) as _,
                )?);
            }
            BorrowPhase::Initialize => {
                connected = Some(reply.cast::<AsyncConnection>()?.clone().unbind())
            }
        }
        loop {
            if connected.is_none()
                && let Some(operation) = request.dial(py)?
            {
                self.phase = BorrowPhase::Dial;
                return async_bridge::wait(
                    async_bridge::hook(py, b"_run")?
                        .call1((py_util::bound_new(py, operation)?, owner.bind(py)))?,
                );
            }
            if let Some(conn) = request.deliver(py, connected.take())? {
                return Ok((true, conn.into_any()));
            }
        }
    }
}

struct ReturnFlow {
    connection: Conn,
    primary: Option<Py<PyAny>>,
    scoped: bool,
    entering: bool,
    cleanup: Option<Py<Cleanup>>,
    reset: Option<Conn>,
}
async_bridge::stepper!(ReturnStep, ReturnFlow, connection, primary, cleanup, reset);
pub(crate) fn return_connection<'py>(
    connection: &Bound<'py, AsyncConnection>,
    primary: Option<Py<PyAny>>,
    scoped: bool,
    entering: bool,
) -> PyResult<Bound<'py, PyAny>> {
    ReturnFlow {
        connection: connection.clone().unbind(),
        primary,
        scoped,
        entering,
        cleanup: None,
        reset: None,
    }
    .drive(connection.py())
}
impl ReturnFlow {
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        let conn = self.connection.get();
        let cancelled = self
            .primary
            .as_ref()
            .is_some_and(|v| async_bridge::cancelled(v.bind(py)));
        let result = (|| {
            if let Some(error) = error {
                return Err(error);
            }
            let operation = if self.cleanup.is_none() {
                let Some(cleanup) = conn.pool_return(py, cancelled, self.entering)? else {
                    return Ok((true, py.None()));
                };
                self.cleanup = Some(py_util::py_new(py, cleanup)?);
                Some(
                    self.cleanup
                        .as_ref()
                        .ok_or_else(|| inactive(py))?
                        .get()
                        .start(py)?,
                )
            } else {
                if let Ok(remote) = reply.cast::<async_bridge::RemoteFailure>() {
                    return Err(PyErr::from_value(remote.get().0.bind(py).clone()));
                }
                if self.reset.is_none() && !reply.is_none() {
                    self.reset = Some(reply.cast::<AsyncConnection>()?.clone().unbind());
                }
                if let Some(reset) = &self.reset {
                    reset
                        .get()
                        .initialize(py)
                        .map_err(|e| errors::at(py, e, "connect"))?
                        .map(|op| py_util::py_new(py, op).map(Py::into_any))
                        .transpose()?
                } else {
                    None
                }
            };
            let cleanup = self.cleanup.as_ref().ok_or_else(|| inactive(py))?;
            if let Some(operation) = operation {
                let native = operation.cast_bound::<Operation>(py)?.get();
                native.pool_maintenance();
                native.on_abandon(Arc::downgrade(&cleanup.get().checkout) as _);
                let kwargs = py_util::dict_new(py)?;
                kwargs.set_item(
                    pyo3::types::PyString::from_bytes(py, b"cleanup")?,
                    cleanup.bind(py),
                )?;
                return async_bridge::wait(
                    async_bridge::hook(py, b"_run")?.call((operation,), Some(&kwargs))?,
                );
            }
            cleanup
                .get()
                .finish(py, self.reset.as_ref().map(|c| c.clone_ref(py)))?;
            Ok((true, py.None()))
        })();
        let Err(error) = result else {
            return result;
        };
        let value = error.value(py).as_any();
        if let Some(cleanup) = &self.cleanup {
            if let Some(reset) = &self.reset {
                reset.get().retire();
            }
            cleanup.get().discard(async_bridge::cancelled(value));
            if self.primary.is_none()
                && error.is_instance_of::<PyException>(py)
                && reply.is_instance_of::<async_bridge::RemoteFailure>()
            {
                return Ok((true, py.None()));
            }
        } else if self.scoped || cancelled {
            conn.abandon(cancelled);
        }
        if let Some(primary) = &self.primary
            && error.is_instance_of::<PyException>(py)
        {
            errors::additional(
                py,
                &PyErr::from_value(primary.bind(py).clone()),
                error,
                "connection.close",
            );
            Ok((true, py.None()))
        } else {
            Err(error)
        }
    }
}

impl PoolTransaction {
    fn preflight(&self, py: Python<'_>) -> PyResult<Py<AsyncPool>> {
        let pool = &self.pool.get().shared;
        pool.bind(py)?;
        if self.used.swap(true, SeqCst) {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Transaction was already entered",
            ));
        }
        Ok(self.pool.clone_ref(py))
    }
    fn new_scope(&self, py: Python<'_>, connection: Conn) -> PyResult<Py<Transaction>> {
        crate::py_util::py_new(py, Transaction::new(connection, None))
    }
    fn claim(&self, conn: Conn, scope: Py<Transaction>) {
        let mut active = lock(&self.active);
        let old = active.replace((conn, scope));
        if let Some((_, scope)) = active.as_ref() {
            scope.get().claimed();
        }
        drop(active);
        drop(old);
    }
    fn take(&self, py: Python<'_>) -> PyResult<(Conn, Py<Transaction>)> {
        self.pool.get().shared.bind(py)?;
        let active = lock(&self.active).take();
        active.ok_or_else(|| inactive(py))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum TransactionPhase {
    Enter,
    Borrow,
    Claim,
    Exit,
    Release,
    Returned,
}
struct PoolTransactionFlow {
    owner: Py<PoolTransaction>,
    phase: TransactionPhase,
    connection: Option<Conn>,
    scope: Option<Py<Transaction>>,
    primary: Option<Py<PyAny>>,
    propagate: bool,
}
async_bridge::stepper!(
    PoolTransactionStep,
    PoolTransactionFlow,
    owner,
    connection,
    scope,
    primary
);
impl PoolTransactionFlow {
    fn start<'py>(
        owner: &Bound<'py, PoolTransaction>,
        value: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self {
            owner: owner.clone().unbind(),
            phase: if value.is_some() {
                TransactionPhase::Exit
            } else {
                TransactionPhase::Enter
            },
            connection: None,
            scope: None,
            primary: value.filter(|v| !v.is_none()).map(|v| v.clone().unbind()),
            propagate: false,
        }
        .drive(owner.py())
        .inspect_err(|_| {
            if value.is_some()
                && let Ok((conn, scope)) = owner.get().take(owner.py())
            {
                scope.get().release();
                conn.get().abandon(false);
            }
        })
    }
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        use TransactionPhase::*;
        let owner = self.owner.get();
        let result = (|| {
            if let Some(error) = error {
                return Err(error);
            }
            match self.phase {
                Enter => {
                    let pool = owner.preflight(py)?;
                    self.phase = Borrow;
                    async_bridge::wait(borrow(pool.bind(py))?)
                }
                Borrow => {
                    let conn = reply.cast::<AsyncConnection>()?;
                    self.connection = Some(conn.clone().unbind());
                    self.phase = Claim;
                    let scope = owner.new_scope(py, conn.clone().unbind())?;
                    self.scope = Some(scope.clone_ref(py));
                    async_bridge::wait(crate::async_transaction::enter(scope.bind(py))?)
                }
                Claim => {
                    owner.claim(
                        self.connection.take().ok_or_else(|| inactive(py))?,
                        self.scope.take().ok_or_else(|| inactive(py))?,
                    );
                    Ok((true, reply.clone().unbind()))
                }
                Exit => {
                    let (conn, scope) = owner.take(py)?;
                    self.connection = Some(conn);
                    self.scope = Some(scope.clone_ref(py));
                    self.phase = Release;
                    async_bridge::wait(crate::async_transaction::exit(
                        scope.bind(py),
                        self.primary.as_ref().unwrap_or(&py.None()).bind(py),
                    )?)
                }
                Release => Ok((true, py.None())),
                Returned => Ok((true, py.None())),
            }
        })();
        if matches!(result, Ok((false, _))) || self.connection.is_none() {
            return result;
        }
        if self.phase == Returned {
            return self.finish_return(py, result);
        }
        let conn = self.connection.as_ref().ok_or_else(|| inactive(py))?;
        if let Err(error) = result {
            if self.phase == Release
                && let Some(scope) = &self.scope
            {
                scope.get().release();
            }
            let cancelled = async_bridge::cancelled(error.value(py).as_any());
            if !error.is_instance_of::<PyException>(py) && !(self.phase == Claim && cancelled) {
                conn.get().abandon(cancelled);
                return Err(error);
            }
            if let Some(primary) = &self.primary {
                errors::additional(
                    py,
                    &PyErr::from_value(primary.bind(py).clone()),
                    error,
                    "transaction.exit",
                );
            } else {
                self.primary = Some(error.into_value(py).into_any());
                self.propagate = true;
            }
        }
        let entering = self.phase == Claim;
        self.phase = Returned;
        match return_connection(
            conn.bind(py),
            self.primary.as_ref().map(|v| v.clone_ref(py)),
            true,
            entering,
        ) {
            Ok(work) => async_bridge::wait(work),
            Err(error) => self.finish_return(py, Err(error)),
        }
    }
    fn finish_return(&self, py: Python<'_>, result: Step) -> Step {
        if let Err(error) = result {
            if let Some(conn) = &self.connection {
                conn.get()
                    .abandon(async_bridge::cancelled(error.value(py).as_any()));
            }
            if let Some(primary) = &self.primary
                && error.is_instance_of::<PyException>(py)
            {
                errors::additional(
                    py,
                    &PyErr::from_value(primary.bind(py).clone()),
                    error,
                    "connection.close",
                );
            } else {
                if !self.propagate
                    && let Some(scope) = &self.scope
                    && scope.get().exit_confirmed()
                {
                    // Without a promoted exit failure, a primary error is the
                    // business exception that selected ROLLBACK on entry to exit.
                    let commit = self.primary.is_none();
                    scope.get().confirmed(py, error.value(py).as_any(), commit);
                }
                return Err(error);
            }
        }
        if self.propagate
            && let Some(primary) = &self.primary
        {
            return Err(PyErr::from_value(primary.bind(py).clone()));
        }
        Ok((true, py.None()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_pool(check: impl Fn(Python<'_>, &Arc<Shared>) -> PyResult<()>) -> PyResult<()> {
        crate::in_fresh_process(["pool"], |_| {
            Python::initialize();
            Python::attach(|py| {
                let module = PyModule::new(py, "native")?;
                crate::_sqlaero(&module)?;
                let globals = py_util::dict_new(py)?;
                globals.set_item("native", module)?;
                py.run(
                    c"
import asyncio
loop = asyncio.new_event_loop()
asyncio.events._set_running_loop(loop)
pool = native.AsyncPool(native.ConnectOptions(user='offline'), max_size=1)
",
                    Some(&globals),
                    None,
                )?;
                let pool = globals
                    .get_item("pool")?
                    .unwrap()
                    .cast_into::<AsyncPool>()?;
                let result = check(py, &pool.get().shared);
                py.run(
                    c"asyncio.events._set_running_loop(None)\nloop.close()",
                    Some(&globals),
                    None,
                )?;
                result
            })
        })
    }

    fn node(py: Python<'_>, pool: &Arc<Shared>, pid: u32) -> PyResult<Arc<Node>> {
        Ok(Arc::new(Node {
            pool: pool.clone(),
            owner: pool.bind(py)?,
            pid,
            start: Instant::now(),
            state: Mutex::default(),
            next_notice: Mutex::default(),
        }))
    }

    #[test]
    fn timer_order_disarm_generation_and_reuse() -> PyResult<()> {
        with_pool(|py, pool| {
            let node = node(py, pool, id())?;
            let start = Instant::now();
            let runtime = tokio::runtime::Builder::new_current_thread().build()?;
            let mut timers = lock(&pool.timers);
            let mut expected = Vec::new();
            for n in 0..129 {
                let deadline = start + Duration::from_millis((n * 17) % 13);
                let (index, seq) = timers.insert(&node, deadline).unwrap();
                expected.push((deadline, seq, index));
            }
            let (_, seq, index) = expected.remove(37);
            drop(timers);
            pool.disarm((index, seq));
            pool.disarm((index, seq));
            let mut timers = lock(&pool.timers);
            timers.armed = Some(ArmedTimer {
                deadline: start,
                abort: runtime.spawn(std::future::pending::<()>()).abort_handle(),
                id: seq,
                runtime_gen: 7,
            });
            expected.sort_unstable();
            for (deadline, seq, index) in expected {
                assert_eq!(timers.heap[0], index);
                assert_eq!(timers.slots[index].key, (deadline, seq));
                timers.remove(index);
            }
            assert!(timers.covers(start, 7));
            assert!(!timers.covers(start, 8));
            assert_eq!(
                timers.slots.capacity() + timers.free.capacity() + timers.heap.capacity(),
                0
            );
            let (index, next) = timers.insert(&node, start).unwrap();
            assert!(next > 129);
            drop(timers);
            pool.disarm((index, 1));
            assert_eq!(lock(&pool.timers).heap.len(), 1);
            pool.disarm((index, next));
            assert!(lock(&pool.timers).armed.is_none());
            Ok(())
        })
    }

    #[test]
    fn dropped_worker_abandons_current_and_all_linked_notices() -> PyResult<()> {
        with_pool(|py, pool| {
            let mut nodes = Vec::new();
            for i in 0..130 {
                let node = node(py, pool, id())?;
                assert!(node.settle_timer(QueueOutcome::TimedOut, Exit::Timeout));
                assert_eq!(lock(&pool.notices).push(&node), i == 0);
                nodes.push(node);
            }
            let current = lock(&pool.notices).pop().unwrap();
            assert!(Arc::ptr_eq(&current, &nodes[0]));
            drop(NoticeWorker {
                pool: Some(pool.clone()),
                current: Some(current),
            });
            for node in nodes {
                assert!(matches!(lock(&node.state).outcome, QueueOutcome::Finished));
                assert_eq!(Arc::strong_count(&node), 1);
            }
            assert!(!lock(&pool.notices).running);
            Ok(())
        })
    }

    #[test]
    fn expired_wait_wakes_locally_before_start_returns() -> PyResult<()> {
        with_pool(|py, pool| {
            let wait = QueueWait {
                node: node(py, pool, id())?,
                timeout: Some(Duration::ZERO),
            };
            let future = py.import("asyncio")?.getattr("Future")?.call0()?;
            let globals = py_util::dict_new(py)?;
            globals.set_item("waiter", &future)?;
            let wake = py.eval(c"lambda: waiter.set_result(None)", Some(&globals), None)?;
            future.setattr("_wake_local", wake)?;
            wait.start(&future)?;
            assert!(future.call_method0("done")?.is_truthy()?);
            let error = wait.deliver(py).unwrap_err();
            assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65557);
            Ok(())
        })
    }

    #[test]
    fn expired_wait_rejects_unreachable_notification() -> PyResult<()> {
        with_pool(|py, pool| {
            // A stale process identity makes notify reject the post even
            // though the owning loop check succeeds.
            let wait = QueueWait {
                node: node(py, pool, id().wrapping_add(1))?,
                timeout: Some(Duration::ZERO),
            };
            let future = py.import("asyncio")?.getattr("Future")?.call0()?;
            let error = wait.start(&future).unwrap_err();
            assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65547);
            assert!(matches!(
                lock(&wait.node.state).outcome,
                QueueOutcome::Finished
            ));
            Ok(())
        })
    }
}
