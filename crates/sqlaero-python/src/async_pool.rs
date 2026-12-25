#![deny(unsafe_code)]
//! Loop-owned pool operations over the shared FIFO state machine.
use crate::{
    async_bridge::{self, Acquire, BoundLoop, Operation, Wake},
    async_connection::{self, AsyncConnection, Job, Kind},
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
    process::id,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::task::AbortHandle;

type Conn = Py<AsyncConnection>;
type Transfer = Grant<Conn, OpenError>;
fn visit_grant(visit: &PyVisit<'_>, grant: &Transfer) -> Result<(), PyTraverseError> {
    match grant {
        Grant::Candidate(_, entry, _) => visit.call(&entry.value),
        Grant::Failed(OpenError::Saved(owner)) => visit.call(owner),
        _ => Ok(()),
    }
}
type Sender = std::sync::Weak<Node>;
type Turn<'a> = pool::Turn<'a, Conn, Sender, OpenError>;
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
struct Shared {
    core: Mutex<pool::Pool<Conn, Sender, OpenError>>,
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
    fn release(&self, slot: Slot, outcome: Return<Conn>) {
        self.return_slot(None, slot, outcome);
    }
    fn return_slot(&self, local: Option<Python<'_>>, slot: Slot, outcome: Return<Conn>) {
        let mut expired = Vec::new();
        if let Ok(Some(late)) = self.dispatch(local, |turn| {
            turn.release(slot, outcome, Instant::now(), &mut expired)
        }) {
            late.value.get().retire();
        }
        for entry in expired {
            entry.value.get().retire();
        }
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
}
#[derive(Default)]
struct QueueState {
    ticket: Option<Waiter>,
    future: Option<async_bridge::Waiter>,
    notified: bool,
    timer: Option<AbortHandle>,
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
            timer.abort();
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

    fn timeout(self: &Arc<Self>) {
        let ticket = {
            let mut state = lock(&self.state);
            if !matches!(state.outcome, QueueOutcome::Waiting) {
                return;
            }
            state.outcome = QueueOutcome::TimedOut;
            state.ticket.take()
        };
        if let Some(ticket) = ticket {
            self.pool.revoke(ticket, None, Exit::Timeout);
        }
        if !async_bridge::notify(self, None) {
            self.abandon();
        }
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
            timer.abort()
        }
        if let Some(ticket) = old.ticket {
            let grant = match old.outcome {
                QueueOutcome::Granted(Grant::Candidate(slot, entry, _))
                    if entry.value.get().native.is_closed() =>
                {
                    entry.value.get().retire();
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
    fn confirm(&self) -> bool {
        let mut state = lock(&self.state);
        if state.notified
            || matches!(
                state.outcome,
                QueueOutcome::Waiting | QueueOutcome::Finished
            )
        {
            return false;
        }
        state.notified = true;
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
            future.call_method0("_wake")?;
            return Ok(());
        }
        if !matches!(state.outcome, QueueOutcome::Waiting) || state.future.is_some() {
            drop(state);
            return Err(inactive(py));
        }
        state.future = Some(reference);
        drop(state);
        if let Some(duration) = self.timeout {
            let start = node.start;
            let weak = Arc::downgrade(node);
            let failure = weak.clone();
            let shutdown = async_bridge::OnShutdown(weak.clone());
            let handle = runtime.spawn(
                async_rt::ownership(None),
                async move {
                    let _shutdown = shutdown;
                    tokio::time::sleep(duration.saturating_sub(start.elapsed())).await;
                },
                move |()| {
                    if let Some(node) = weak.upgrade() {
                        node.timeout()
                    }
                },
                move || {
                    if let Some(node) = failure.upgrade() {
                        node.fault()
                    }
                },
            )?;
            let mut state = lock(&node.state);
            if matches!(state.outcome, QueueOutcome::Waiting) {
                state.timer = Some(handle);
            } else {
                drop(state);
                handle.abort();
            }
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
            Grant::Failed(OpenError::Saved(error)) => Err(error.borrow(py).restore(py)),
            Grant::Failed(OpenError::CaptureFailed) => Err(errors::memory_error(py)),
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
        let core = pool::Pool::new(config, id())
            .map_err(|msg| errors::builtin_message::<PyValueError>(py, msg))?;
        Ok(Self {
            shared: Arc::new(Shared {
                options: options.unbind(),
                config,
                core: Mutex::new(core),
                owner: Mutex::default(),
            }),
        })
    }
    #[getter]
    fn options(&self, py: Python<'_>) -> Py<ConnectOptions> {
        self.shared.options.clone_ref(py)
    }
    #[getter]
    fn min_size(&self) -> usize {
        self.shared.config.min_size
    }
    #[getter]
    fn max_size(&self) -> usize {
        self.shared.config.max_size
    }
    #[getter]
    fn max_waiting(&self) -> Option<usize> {
        self.shared.config.max_waiting
    }
    #[getter]
    fn closed(&self) -> bool {
        self.shared.snapshot().0 == State::Closed
    }
    #[getter]
    fn acquire_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.shared.config.acquire_timeout)
    }
    #[getter]
    fn max_idle_time<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.shared.config.max_idle_time)
    }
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
        crate::py_util::no_pickle(py, "Pool objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.shared.options)?;
        // QueueWait owns each live Node. Its weak sender is not another edge.
        for value in lock(&self.shared.core).retained_values() {
            match value {
                Ok(conn) => visit.call(conn)?,
                Err(OpenError::Saved(owner)) => visit.call(owner)?,
                Err(OpenError::CaptureFailed) => {}
            }
        }
        if let Some((_, owner)) = &*lock(&self.shared.owner) {
            visit.call(owner)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        drop(self.shared.turn(|turn| turn.close()));
        let owner = lock(&self.shared.owner).take();
        drop(owner);
    }
    /// Warm the minimum size concurrently.
    fn open<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_pool_open", (slf, false))
    }
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_pool_open", (slf, true))
    }
    /// Seal the pool and close all idle sessions.
    fn close<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_pool_close", (slf, slf.py().None()))
    }
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        _typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        _tb: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_pool_close", (slf, value))
    }
    /// Return a single-use awaitable and asynchronous context manager.
    fn acquire(slf: &Bound<'_, Self>) -> PyResult<Acquire> {
        Ok(Acquire::new(slf.getattr("_borrow")?.unbind()))
    }
    fn _borrow<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_borrow", (slf,))
    }
    fn _start(&self, py: Python<'_>, opening: bool) -> PyResult<Py<PyAny>> {
        let pool = &self.shared;
        let owner = pool.bind(py)?;
        let start = Instant::now();
        // Immediate checkout and idempotent open never need a notification.
        let mut receiver = None;
        let node_owner = owner.clone_ref(py);
        let register = || {
            let node = Arc::new(Node {
                pool: pool.clone(),
                owner: node_owner,
                pid: id(),
                start,
                state: Mutex::default(),
            });
            let sender = Arc::downgrade(&node);
            receiver = Some(node);
            sender
        };
        let wait = if opening {
            match pool
                .turn(|turn| turn.begin_open(start, register))
                .map_err(|_| errors::memory_error(py))?
            {
                Open::Ready => return Ok(py.None()),
                Open::Closed => return Err(closed(py)),
                Open::Start(ticket) => {
                    return Ok(crate::py_util::py_new(
                        py,
                        Warmup {
                            pool: pool.clone(),
                            owner: Mutex::new(Some(owner)),
                            round: Mutex::new(Some(ticket)),
                            dials: Mutex::default(),
                        },
                    )?
                    .into_any());
                }
                Open::Pending(ticket) => (ticket, None),
            }
        } else {
            let mut expired = Vec::new();
            match pool
                .turn(|turn| turn.acquire_with(start, &mut expired, register))
                .map_err(|_| errors::memory_error(py))?
            {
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
                pool::Acquire::RejectWaitLimit => {
                    return Err(errors::client(
                        py,
                        ClientErrorCode::PoolWaitLimit,
                        "Pool waiting limit reached",
                    ));
                }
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
    fn _seal(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.shared.bind(py)?;
        let (epoch, idle) = self.shared.turn(|turn| (turn.epoch(), turn.close()));
        let values = py_util::tuple_from_values(
            py,
            idle.into_iter()
                .map(|entry| Ok(entry.value.into_bound(py).into_any())),
        )?;
        Ok(py_util::tuple_from_ready(
            py,
            [py_util::int_u64(py, epoch)?.into_any(), values.into_any()],
        )?
        .into_any()
        .unbind())
    }
    fn _cancel_close(&self, epoch: u64) {
        self.shared.turn(|turn| turn.cancel(epoch));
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
struct Reservation {
    dial: pool::Dial,
    socket: Arc<AtomicBool>,
    timing: Timing,
}
#[pyclass(frozen)]
struct Warmup {
    pool: Arc<Shared>,
    owner: Mutex<Option<Py<BoundLoop>>>,
    round: Mutex<Option<pool::Opening>>,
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
        let timing = timing(py, &self.pool, Instant::now())?;
        let round = lock(&self.round);
        let Some(owner) = round.as_ref() else {
            drop(round);
            return Err(inactive(py));
        };
        let mut dials = lock(&self.dials);
        if dials.try_reserve(1).is_err() {
            drop(dials);
            drop(round);
            return Err(errors::memory_error(py));
        }
        // Reserving a dial cannot enqueue wakeups. A general dispatch here
        // could post a pending notification while both warmup locks are held.
        let (dial, inherited) = {
            let mut core = lock(&self.pool.core);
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
            dial,
            socket: Arc::clone(&socket),
            timing,
        }));
        drop(dials);
        drop(round);
        drop(inherited);
        Ok(Some((
            index,
            async_connection::dial(
                py,
                bound,
                &self.pool.options.get().config,
                None,
                Some(socket),
                None,
            )?,
        )))
    }
    fn connected(&self, py: Python<'_>, index: usize, connection: Conn) -> PyResult<()> {
        self.checked_owner(py)?;
        let reservation = lock(&self.dials).get_mut(index).and_then(Option::take);
        let reservation = reservation.ok_or_else(|| inactive(py))?;
        let mut timing = reservation.timing;
        timing.last_used = Instant::now();
        let entry = Entry {
            value: connection,
            timing,
        };
        // Close can win while several dials are still running. Settle every
        // late success independently and let finish report the terminal state.
        if let Err(late) = self
            .pool
            .turn(|turn| turn.connect_succeeded(reservation.dial, entry))
        {
            late.value.get().retire();
        }
        Ok(())
    }
    fn failed(&self, py: Python<'_>, index: usize, value: &Bound<'_, PyAny>) {
        let Some(reservation) = lock(&self.dials).get_mut(index).and_then(Option::take) else {
            return;
        };
        let failure = Failure::Error(OpenError::capture(py, &PyErr::from_value(value.clone())));
        drop(self.pool.turn(|turn| {
            turn.connect_failed_with(reservation.dial, &failure, |error| error.clone_ref(py))
        }));
    }
    fn finish(&self, py: Python<'_>) -> PyResult<()> {
        self.checked_owner(py)?;
        let owner = lock(&self.round).take();
        let owner = owner.ok_or_else(|| inactive(py))?;
        let expired = self
            .pool
            .turn(|turn| turn.finish_open(&owner, Instant::now()));
        expired.map(drop).ok_or_else(|| closed(py))
    }
    fn stop(&self, cancelled: bool) {
        let Some(owner) = lock(&self.round).take() else {
            return;
        };
        let destroyed = lock(&self.dials)
            .iter()
            .flatten()
            .filter(|entry| entry.socket.load(SeqCst))
            .count();
        drop(self.pool.turn(|turn| {
            if cancelled {
                turn.cancel_parallel_open(owner, destroyed)
            } else {
                turn.fail_parallel_open(owner, destroyed)
            }
        }));
    }
}

#[pyclass(frozen)]
struct Request {
    pool: Arc<Shared>,
    grant: Mutex<Option<Transfer>>,
    dialing: Mutex<Option<(Timing, Arc<AtomicBool>)>>,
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
                pool,
                grant: Mutex::new(Some(grant)),
                dialing: Mutex::default(),
                probe_slot: Mutex::default(),
                budget,
            },
        )?
        .into_any())
    }
    fn store_grant(&self, grant: Transfer) {
        let previous = lock(&self.grant).replace(grant);
        drop(previous);
    }
    fn reusable(entry: &Entry<Conn>, probe: bool) -> bool {
        let native = &entry.value.get().native;
        !native.is_closed() && (!probe || native.try_command().is_ok())
    }
    fn publish(
        &self,
        py: Python<'_>,
        slot: Slot,
        entry: Entry<Conn>,
        probe: bool,
    ) -> PyResult<Option<Conn>> {
        if !Self::reusable(&entry, probe) {
            self.store_grant(Grant::Candidate(slot, entry, probe));
            self.replace(py)?;
            return Ok(None);
        }
        if let Err(kind) = self.budget.check() {
            self.store_grant(Grant::Candidate(slot, entry, false));
            return Err(errors::timeout(py, kind));
        }
        match self
            .pool
            .turn(|turn| turn.publish(slot, entry.timing, Instant::now()))
        {
            pool::Publication::Delivered(slot) => {
                *lock(entry.value.get().checkout()) = Some(Checkout {
                    pool: self.pool.clone(),
                    slot,
                    timing: entry.timing,
                });
                Ok(Some(entry.value))
            }
            pool::Publication::Replace(dial) => {
                entry.value.get().retire();
                self.store_grant(Grant::Connect(dial));
                Ok(None)
            }
            pool::Publication::Closed(slot) => {
                entry.value.get().retire();
                self.pool.release(slot, Return::Discard);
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
        if let Some(grant) = &*lock(&self.grant) {
            visit_grant(&visit, grant)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        let grant = lock(&self.grant).take();
        if let Some(grant) = grant {
            drop(
                self.pool
                    .turn(|turn| turn.relay_unclaimed(grant, Instant::now())),
            );
        }
    }
    // The loop may stall between preparing an operation and starting it.
    fn check_start(&self, py: Python<'_>) -> PyResult<()> {
        if let Err(kind) = self.budget.check() {
            lock(&self.dialing).take();
            return Err(errors::timeout(py, kind));
        }
        Ok(())
    }
    fn probe(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        crate::control::check(py, &self.budget)?;
        let conn = match &*lock(&self.grant) {
            Some(Grant::Candidate(_, entry, true)) => entry.value.clone_ref(py),
            _ => return Ok(None),
        };
        conn.get().check(py)?;
        let operation =
            conn.get()
                .prepare(py, Kind::Ping, py.None().bind(py), None, Some(&self.budget))?;
        let slot = operation.cast_bound::<Operation>(py)?.get().slot();
        *lock(&self.probe_slot) = slot;
        Ok(Some(operation))
    }
    fn replace(&self, py: Python<'_>) -> PyResult<()> {
        if lock(&self.probe_slot)
            .take()
            .is_some_and(|slot| slot.failed())
        {
            return Err(async_rt::internal(py));
        }
        let grant = lock(&self.grant).take();
        let Some(Grant::Candidate(slot, entry, _)) = grant else {
            return Err(inactive(py));
        };
        entry.value.get().retire();
        if let Err(kind) = self.budget.check() {
            self.pool.release(slot, Return::Discard);
            return Err(errors::timeout(py, kind));
        }
        let dial = self
            .pool
            .turn(|turn| turn.probe_failed(slot))
            .ok_or_else(|| closed(py))?;
        self.store_grant(Grant::Connect(dial));
        Ok(())
    }
    fn dial(&self, py: Python<'_>) -> PyResult<Option<Operation>> {
        if matches!(*lock(&self.grant), Some(Grant::Connect(_))) {
            let owner = self.pool.bind(py)?;
            crate::control::check(py, &self.budget)?;
            let socket = Arc::new(AtomicBool::new(false));
            let timing = timing(py, &self.pool, Instant::now())?;
            let operation = async_connection::dial(
                py,
                owner,
                &self.pool.options.get().config,
                None,
                Some(socket.clone()),
                Some(&self.budget),
            )?;
            *lock(&self.dialing) = Some((timing, socket));
            return Ok(Some(operation));
        }
        Ok(None)
    }
    fn failed(&self, cancelled: bool, error: &Bound<'_, PyAny>) {
        let grant = lock(&self.grant).take();
        let timeout = !cancelled && crate::pool::acquire_deadline(error);
        let dialing = lock(&self.dialing).take();
        let unclaimed = match &grant {
            Some(Grant::Connect(_)) => dialing
                .as_ref()
                .is_none_or(|(_, socket)| cancelled && !socket.load(SeqCst)),
            Some(Grant::Candidate(_, entry, probe)) => Self::reusable(entry, *probe),
            _ => false,
        };
        match grant {
            Some(grant) if unclaimed && (cancelled || timeout) => {
                drop(self.pool.turn(|turn| {
                    let now = Instant::now();
                    if cancelled {
                        turn.cancel_unclaimed(grant, now)
                    } else {
                        turn.relay_unclaimed(grant, now)
                    }
                }));
            }
            Some(Grant::Connect(dial)) => {
                let reason = if cancelled {
                    Failure::Cancelled
                } else {
                    Failure::Error(OpenError::CaptureFailed)
                };
                drop(self.pool.turn(|turn| {
                    turn.connect_failed_with(dial, &reason, |failure| failure.clone_ref(error.py()))
                }));
            }
            Some(Grant::Candidate(slot, entry, _)) => {
                entry.value.get().retire();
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
    #[pyo3(signature=(connection=None))]
    fn deliver(&self, py: Python<'_>, connection: Option<Conn>) -> PyResult<Option<Conn>> {
        self.pool.bind(py)?;
        py.check_signals()?;
        let entry = connection
            .map(|value| -> PyResult<_> {
                let dialing = lock(&self.dialing).take();
                let (timing, _) = dialing.ok_or_else(|| inactive(py))?;
                Ok(Entry { value, timing })
            })
            .transpose()?;
        let grant = lock(&self.grant).take();
        match (grant, entry) {
            (Some(Grant::Connect(dial)), Some(entry)) => {
                match self.pool.turn(|turn| turn.connect_succeeded(dial, entry)) {
                    Ok(Some((slot, entry))) => self.publish(py, slot, entry, false),
                    Ok(None) => Err(inactive(py)),
                    Err(late) => {
                        late.value.get().retire();
                        Err(closed(py))
                    }
                }
            }
            (Some(Grant::Candidate(slot, entry, probe)), None) => {
                self.publish(py, slot, entry, probe)
            }
            (Some(grant), _) => {
                drop(
                    self.pool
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
                    value,
                    timing: self.timing,
                },
                reset,
            ),
        );
    }
}
#[pyclass(frozen)]
pub(crate) struct Cleanup {
    checkout: Mutex<Option<Checkout>>,
    operation: Mutex<Option<Py<PyAny>>>,
    rollback: Mutex<Option<Conn>>,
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
    fn failed(&self, py: Python<'_>, cancelled: bool) -> PyResult<()> {
        self.discard(cancelled);
        if !cancelled {
            let error = py.import("sys")?.call_method0("exception")?;
            if let Ok(native) = error.extract::<PyRef<'_, errors::SQLAeroError>>()
                && matches!(native.code(), Some(py_util::SignedInteger::Small(code)) if *code == ClientErrorCode::InternalState as i128)
            {
                let secondary = PyErr::from_value(error.clone());
                // The bridge catches the cleanup error inside _return. Its
                // explicit primary argument also distinguishes close() in an
                // unrelated exception handler from a failing context exit.
                let primary = py
                    .import("sys")?
                    .call_method0("_getframe")?
                    .getattr("f_locals")?
                    .get_item("primary")?;
                if primary.is_none() {
                    return Err(secondary);
                }
                errors::additional(
                    py,
                    &PyErr::from_value(primary),
                    secondary,
                    "connection.close",
                );
            }
        }
        Ok(())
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
        _scope: Option<&Transaction>,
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
        let result: PyResult<_> = (|| {
            let mut entry = lease.take_physical().map_err(|e| errors::wire(py, e))?;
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
                checkout: Mutex::new(Some(ticket)),
                operation: Mutex::new(operation),
                rollback: Mutex::new(rollback),
            })),
            Err(error) => {
                self.retire();
                ticket.discard(cancelled);
                if matches!(plan, ReturnPlan::Reset | ReturnPlan::Rollback)
                    && error.is_instance_of::<PyException>(py)
                {
                    return Ok(None);
                }
                Err(error)
            }
        }
    }
}

#[pyclass(frozen, name = "_AsyncPoolTransaction", module = "sqlaero._sqlaero")]
pub(crate) struct PoolTransaction {
    pool: Py<AsyncPool>,
    used: AtomicBool,
    active: Mutex<Option<(Conn, Py<Transaction>)>>,
}
#[pymethods]
impl PoolTransaction {
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_pool_transaction_enter", (slf,))
    }
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        _typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        _tb: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        crate::async_bridge::module(slf.py())?.call_method1("_pool_transaction_exit", (slf, value))
    }
    fn _preflight(&self, py: Python<'_>) -> PyResult<Py<AsyncPool>> {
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
    fn _transaction(&self, py: Python<'_>, connection: Conn) -> PyResult<Py<Transaction>> {
        crate::py_util::py_new(py, Transaction::new(connection, None))
    }
    fn _claim(&self, conn: Conn, scope: Py<Transaction>) {
        let mut active = lock(&self.active);
        let old = active.replace((conn, scope));
        if let Some((_, scope)) = active.as_ref() {
            scope.get().claimed();
        }
        drop(active);
        drop(old);
    }
    fn _take(&self, py: Python<'_>) -> PyResult<(Conn, Py<Transaction>)> {
        self.pool.get().shared.bind(py)?;
        let active = lock(&self.active).take();
        active.ok_or_else(|| inactive(py))
    }
    fn __repr__(&self) -> &'static str {
        "_AsyncPoolTransaction()"
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "Pool objects cannot be pickled")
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
