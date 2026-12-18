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
    pool::{self, Acquire, Open, PoolConfig, Return, Slot, State, Timing},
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
    core: pool::Pool<Physical>,
    active: Vec<Weak<NativeConnection>>,
    epoch: u64,
    generation: u64,
}
struct Shared {
    state: Mutex<StateLock>,
    wake: Condvar,
    options: Py<ConnectOptions>,
    config: PoolConfig,
}
fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}
fn closed(py: Python<'_>) -> PyErr {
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
    idle: std::collections::VecDeque<PhysicalSession>,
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

impl StateLock {
    fn enter<R>(
        &mut self,
        inherited: &mut Inherited,
        action: impl FnOnce(&mut pool::Turn<'_, Physical>, &mut Vec<Weak<NativeConnection>>, u64) -> R,
    ) -> (R, bool) {
        let (mut turn, idle) = self.core.enter(process::id());
        inherited.idle = idle;
        if turn.epoch() != self.epoch {
            self.epoch = turn.epoch();
            inherited.active = std::mem::take(&mut self.active);
        }
        let result = action(&mut turn, &mut self.active, self.generation);
        let notify = turn.take_notify_all();
        if notify {
            self.generation = self.generation.wrapping_add(1);
        }
        (result, notify)
    }
}

struct QueueGuard<'a> {
    pool: &'a Shared,
    waiter: Option<pool::Waiter>,
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if let Some(waiter) = self.waiter.take() {
            self.pool
                .transition(|turn, _, _| turn.leave_queue(waiter, Instant::now(), false));
        }
    }
}

impl Shared {
    fn transition<R>(
        &self,
        action: impl FnOnce(&mut pool::Turn<'_, Physical>, &mut Vec<Weak<NativeConnection>>, u64) -> R,
    ) -> R {
        let mut inherited = Inherited::default();
        let (result, notify) = lock(&self.state).enter(&mut inherited, action);
        if notify {
            self.wake.notify_all();
        }
        result
    }

    fn snapshot(&self) -> (State, pool::PoolStats) {
        let mut inherited = Inherited::default();
        let mut state = lock(&self.state);
        state.enter(&mut inherited, |_, _, _| ());
        (state.core.state(), state.core.stats())
    }

    fn wait(&self, py: Python<'_>, generation: u64, deadline: Option<Instant>) -> PyResult<()> {
        let pid = process::id();
        loop {
            py.check_signals()?;
            // A signal handler can fork. The child cannot receive broadcasts
            // from the parent, so re-enter the pool to retire the old epoch.
            if process::id() != pid {
                return Ok(());
            }
            let slice = sqlaero_core::transport::deadline::CONTROL_INTERVAL;
            let duration = deadline.map_or(slice, |end| {
                slice.min(end.saturating_duration_since(Instant::now()))
            });
            if duration.is_zero() {
                return Ok(());
            }
            let changed = py.detach(|| {
                let state = lock(&self.state);
                if state.generation != generation {
                    return true;
                }
                let (state, _) = self
                    .wake
                    .wait_timeout(state, duration)
                    .unwrap_or_else(|e| e.into_inner());
                state.generation != generation
            });
            if changed {
                return py.check_signals();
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
        let late = self.transition(|turn, active, _| {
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
        let attempt = self.setup(py, outer, None);
        let (entry, error) = match attempt {
            Ok(entry) => (Some(entry), None),
            Err(error) => (None, Some(error)),
        };
        let (result, late) = self.transition(|turn, _, _| match turn.connected(dial, entry) {
            Ok(candidate) => (Some(candidate), None),
            Err(late) => (None, late),
        });
        drop(late);
        if let Some(error) = error {
            return Err(error);
        }
        result.ok_or_else(|| closed(py).into())
    }
    fn open(&self, py: Python<'_>) -> PyResult<()> {
        let owner = loop {
            let (decision, generation) =
                self.transition(|turn, _, generation| (turn.begin_open(), generation));
            match decision.map_err(|_| errors::memory_error(py))? {
                Open::Ready => return Ok(()),
                Open::Closed => return Err(closed(py)),
                Open::Pending => self.wait(py, generation, None)?,
                Open::Start(owner) => break owner,
            }
        };
        while let Some(dial) = self.transition(|turn, _, _| turn.warm(&owner)) {
            if let Err(error) = self.dial(py, dial, None) {
                drop(self.transition(|turn, _, _| turn.abort_open(owner)));
                return Err(error.into());
            }
        }
        if self.transition(|turn, _, _| turn.finish_open(&owner)) {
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
        let epoch = self.transition(|turn, _, _| turn.epoch());
        let result = self.acquire_inner(py, deadline, &mut budget);
        if let Err(OpError::Failure(error)) = &result
            && let Ok(native) = error.value(py).extract::<PyRef<'_, errors::SQLAeroError>>()
            && let Some(crate::py_util::SignedInteger::Small(code)) = native.code()
            && *code == ClientErrorCode::PoolAcquireDeadline as i128
        {
            self.transition(|turn, _, _| turn.timeout(epoch));
        }
        result.map_err(PyErr::from)
    }
    fn acquire_inner(
        self: &Arc<Self>,
        py: Python<'_>,
        deadline: Option<Instant>,
        budget: &mut IoBudget,
    ) -> Result<Py<Connection>, OpError> {
        let mut queue = QueueGuard {
            pool: self,
            waiter: None,
        };
        loop {
            py.check_signals().map_err(OpError::Signal)?;
            let mut expired = Vec::new();
            // Observe the wake generation in the same critical section as queue admission.
            let (choice, generation) = self.transition(|turn, _, generation| {
                (
                    turn.acquire_queued(Instant::now(), &mut expired, &mut queue.waiter),
                    generation,
                )
            });
            let choice = choice.map_err(|_| errors::memory_error(py))?;
            drop(expired);
            let (mut slot, physical) = match choice {
                Acquire::Closed => return Err(closed(py).into()),
                Acquire::RejectWaitLimit => {
                    return Err(errors::client(
                        py,
                        ClientErrorCode::PoolWaitLimit,
                        "Pool waiting limit reached",
                    )
                    .into());
                }
                Acquire::Wait(waiter) => {
                    queue.waiter = Some(waiter);
                    self.wait(py, generation, deadline)
                        .map_err(OpError::Signal)?;
                    OpError::check(py, budget)?;
                    continue;
                }
                Acquire::Connect(dial) => self
                    .dial(py, dial, Some(budget))?
                    .ok_or_else(|| closed(py))?,
                Acquire::Candidate(slot, mut physical, ping) => {
                    if ping && let Err(error) = self.exchange(py, &mut physical, budget, false) {
                        drop(physical);
                        self.settle(slot, Return::Discard, None);
                        if matches!(error, OpError::Signal(_)) {
                            return Err(error);
                        }
                        OpError::check(py, budget)?;
                        continue;
                    }
                    (slot, physical)
                }
            };
            // A dial or probe can cross the lifetime boundary. Recheck under
            // the publication lock after all fallible wrapper preparation.
            let expiry = physical.timing.expires_at;
            let wrapped = (|| {
                OpError::check(py, budget)?;
                let conn = connection::checkout(
                    &py.import("sqlaero._sqlaero")?,
                    self.options.get(),
                    physical,
                )?;
                let wrapped = Py::new(py, conn)?;
                OpError::check(py, budget)?;
                Ok(wrapped)
            })();
            let conn = match wrapped {
                Ok(conn) => conn,
                Err(error) => {
                    self.settle(slot, Return::Discard, None);
                    return Err(error);
                }
            };
            let native = Arc::downgrade(&conn.get().native);
            let published = self.transition(|turn, active, _| {
                active.try_reserve(1)?;
                if expiry.is_some_and(|end| Instant::now() >= end) {
                    return Ok::<_, std::collections::TryReserveError>(None);
                }
                let delivered = turn.deliver(&mut slot);
                if delivered {
                    active.push(native.clone());
                }
                Ok(Some(delivered))
            });
            match published {
                Ok(Some(true)) => {
                    *lock(&conn.get().checkout) = Some(Checkout {
                        pool: self.clone(),
                        slot,
                        native,
                    });
                    return Ok(conn);
                }
                Ok(None) => {
                    let outcome = detach(py, conn.get())
                        .map_or(Return::Discard, |entry| Return::Idle(entry, false));
                    self.settle(slot, outcome, None);
                    OpError::check(py, budget)?;
                }
                failed => {
                    self.settle(slot, Return::Discard, None);
                    return Err(OpError::Failure(if failed.is_err() {
                        errors::memory_error(py)
                    } else {
                        closed(py)
                    }));
                }
            }
        }
    }
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let idle = self.transition(|turn, _, _| turn.close());
        let input = self.options.get().config.inputs();
        for entry in idle {
            // A small QUIT often completes without a native control step.
            // Check between entries too, so interruption drops the rest locally.
            py.check_signals()?;
            let native =
                NativeConnection::from_physical(entry, input.limits.total_result_memory_limit);
            if let Ok(lease) = native.try_close_command()
                && let Err(OpError::Signal(error)) = Connection::quit(py, lease, input.timeouts)
            {
                return Err(error);
            }
            py.check_signals()?;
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
                self.discard();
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
            ticket.pool.transition(|_, _, _| ());
        }
        self.native.retire();
    }

    pub(crate) fn force_discard(&self) {
        let mut checkout = lock(&self.checkout);
        let Some(ticket) = checkout.take() else {
            return;
        };
        // The marking thread and the final wire permit share one settlement.
        // Neither the callback nor the pool keeps the native checkout alive.
        let pending = Mutex::new(Some(ticket));
        let settle: Settlement = Arc::new(move |physical| {
            drop(physical);
            if let Some(ticket) = lock(&pending).take() {
                ticket.discard();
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
                ticket.pool.transition(|_, _, _| ());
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
            drop(self.shared.transition(|turn, _, _| turn.close()));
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
fn no_pickle(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyTypeError>(py, "Pool objects cannot be pickled")
}
#[pymethods]
impl Pool {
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
        let config = PoolConfig {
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
        };
        let core = pool::Pool::new(config, process::id())
            .map_err(|msg| errors::builtin_message::<PyValueError>(py, msg))?;
        Ok(Self {
            shared: Arc::new(Shared {
                options: options.unbind(),
                config,
                wake: Condvar::new(),
                state: Mutex::new(StateLock {
                    core,
                    active: Vec::new(),
                    epoch: 0,
                    generation: 0,
                }),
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
    fn __exit__(
        &self,
        py: Python<'_>,
        _ty: &Bound<'_, PyAny>,
        _value: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        self.close(py)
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
        Err(no_pickle(py))
    }
    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        Err(no_pickle(py))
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
}
/// Immutable point-in-time pool counters.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct PoolStats(pool::PoolStats);
#[pymethods]
impl PoolStats {
    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        errors::message(py, format_args!("{:?}", self.0))
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        Err(no_pickle(py))
    }
    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        Err(no_pickle(py))
    }
    #[getter]
    fn total(&self) -> usize {
        self.0.total
    }
    #[getter]
    fn idle(&self) -> usize {
        self.0.idle
    }
    #[getter]
    fn in_use(&self) -> usize {
        self.0.in_use
    }
    #[getter]
    fn connecting(&self) -> usize {
        self.0.connecting
    }
    #[getter]
    fn waiting(&self) -> usize {
        self.0.waiting
    }
    #[getter]
    fn acquires(&self) -> u64 {
        self.0.acquires
    }
    #[getter]
    fn waits(&self) -> u64 {
        self.0.waits
    }
    #[getter]
    fn wait_seconds(&self) -> f64 {
        self.0.wait_seconds
    }
    #[getter]
    fn timeouts(&self) -> u64 {
        self.0.timeouts
    }
    #[getter]
    fn rejections(&self) -> u64 {
        self.0.rejections
    }
    #[getter]
    fn connects(&self) -> u64 {
        self.0.connects
    }
    #[getter]
    fn connect_errors(&self) -> u64 {
        self.0.connect_errors
    }
    #[getter]
    fn resets(&self) -> u64 {
        self.0.resets
    }
    #[getter]
    fn discards(&self) -> u64 {
        self.0.discards
    }
    #[getter]
    fn expirations(&self) -> u64 {
        self.0.expirations
    }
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
            conn.get().force_discard();
            return Err(error);
        }
        *lock(&self.scope) = Some(scope);
        Ok(conn)
    }
    fn __exit__(
        &self,
        py: Python<'_>,
        _ty: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let scope = lock(&self.scope).take();
        let scope = scope.ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::SessionState,
                "No active pool transaction",
            )
        })?;
        let result = scope.finish_scope(py, value, true);
        let conn = scope.connection.get();
        if let Err(error) = conn.close_impl(py) {
            // A failed command claim already retired the pooled checkout and
            // recorded the busy exit. The same permit can still be in flight.
            let retired_busy = error.is_instance_of::<errors::InterfaceBusyError>(py)
                && lock(&conn.checkout).is_none();
            conn.force_discard();
            if value.is_none() && result.is_ok() {
                return Err(error);
            }
            if !retired_busy {
                let primary = match &result {
                    Err(primary) => primary.clone_ref(py),
                    Ok(_) => PyErr::from_value(value.clone()),
                };
                errors::additional(py, &primary, error, "connection.close");
            }
        }
        result
    }
}
