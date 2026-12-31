#![deny(unsafe_code)]
//! Process-local executor. Only operation windows may retain a generation.

#[cfg(feature = "internal-probes")]
pub(super) mod probe;

use crate::{errors::memory_error, py_util::dict_new};
use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    types::{PyCFunction, PyDict},
};
use sqlaero_core::session::shared::SharedOperationSlot;
use sqlaero_core::transport::asynchronous::AsyncBlockingGate;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::Duration;
#[cfg(any(test, feature = "internal-probes"))]
use std::time::Instant;
use std::{
    future::poll_fn,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    process::id,
    task::Poll,
};
use tokio::runtime::{Builder, Runtime};

const BLOCKING: usize = 16;
const NOTIFY_BLOCKING: usize = 2;
const TIMEOUT: Duration = Duration::from_secs(2);
static CURRENT: RwLock<Option<Arc<PidRuntime>>> = RwLock::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static PAUSED: AtomicBool = AtomicBool::new(false);
static EXITING: AtomicBool = AtomicBool::new(false);
static NOTIFYING: AtomicUsize = AtomicUsize::new(0);
static DRAIN_LOCK: Mutex<()> = Mutex::new(());
static DRAINED: Condvar = Condvar::new();
static TRANSPORTS: Mutex<WeakRegistry<dyn ForkTransport>> = Mutex::new(WeakRegistry::new());
static EXIT_HOOKS: Mutex<Vec<fn()>> = Mutex::new(Vec::new());

/// Sweep a bounded number of slots per registration, including after a burst.
pub(crate) struct WeakRegistry<T: ?Sized> {
    entries: Vec<Weak<T>>,
    cursor: usize,
}

impl<T: ?Sized> WeakRegistry<T> {
    pub(crate) const fn new() -> Self {
        Self {
            entries: Vec::new(),
            cursor: 0,
        }
    }

    pub(crate) fn insert(
        &mut self,
        entry: Weak<T>,
    ) -> Result<(), std::collections::TryReserveError> {
        for _ in 0..self.entries.len().min(8) {
            if self.cursor >= self.entries.len() {
                self.cursor = 0;
            }
            if self.entries[self.cursor].strong_count() == 0 {
                self.entries.swap_remove(self.cursor);
            } else {
                self.cursor += 1;
            }
        }
        let len = self.entries.len();
        if len < self.entries.capacity() / 4 {
            self.entries.shrink_to((len * 2).max(16));
        }
        self.entries.try_reserve(1)?;
        self.entries.push(entry);
        Ok(())
    }

    pub(crate) fn take(&mut self) -> Vec<Weak<T>> {
        self.cursor = 0;
        std::mem::take(&mut self.entries)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct PidRuntime {
    pid: u32,
    workers: usize,
    gate: Arc<AsyncBlockingGate>,
    pub(crate) notices: Arc<tokio::sync::Semaphore>,
    runtime: Mutex<Option<Runtime>>,
}

impl PidRuntime {
    pub(crate) fn reattach(
        &self,
        connection: &sqlaero_core::session::shared::Connection,
    ) -> PyResult<()> {
        let handle = self
            .runtime
            .lock()
            .map_err(|poison| {
                drop(poison);
                connection.retire();
                Python::attach(internal)
            })?
            .as_ref()
            .map(|rt| rt.handle().clone());
        let _entered = handle.as_ref().ok_or_else(unavailable)?.enter();
        connection.reattach_tokio().map_err(|error| {
            use sqlaero_core::session::shared::{AccessError, CloseError};
            match error {
                CloseError::Access(AccessError::Poisoned)
                | CloseError::Wire(sqlaero_core::protocol::framing::WireError::Poisoned) => {
                    connection.retire();
                    Python::attach(internal)
                }
                _ => unavailable(),
            }
        })
    }

    pub(crate) fn spawn<F, C, H, P, D: Send + 'static>(
        &self,
        ownership: Ownership<D>,
        future: F,
        complete: C,
        failed: H,
    ) -> Result<tokio::task::AbortHandle, Unavailable>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
        C: FnOnce(F::Output) -> P + Send + 'static,
        P: Publish + Send + 'static,
        H: FnOnce() + Send + 'static,
    {
        let Ownership { slot, driver } = ownership;
        let task = Task {
            future: Some(future),
            slot,
            driver,
            failed: Some(failed),
        };
        if self.pid != id() || !open() {
            return Err(Unavailable::Closed);
        }
        let handle = self
            .runtime
            .lock()
            .map_err(|_| Unavailable::Poisoned)?
            .as_ref()
            .map(|rt| rt.handle().clone())
            .ok_or(Unavailable::Closed)?;
        catch_unwind(AssertUnwindSafe(|| {
            handle.spawn(task.run(complete)).abort_handle()
        }))
        .map_err(|_| Unavailable::Closed)
    }
}

pub(crate) enum Unavailable {
    Closed,
    Poisoned,
}
impl From<Unavailable> for PyErr {
    fn from(error: Unavailable) -> Self {
        match error {
            Unavailable::Closed => unavailable(),
            Unavailable::Poisoned => Python::attach(internal),
        }
    }
}

pub(crate) fn internal(py: Python<'_>) -> PyErr {
    crate::errors::client(
        py,
        sqlaero_core::error::ClientErrorCode::InternalState,
        "asynchronous task failed",
    )
}

pub(crate) fn open() -> bool {
    !is_exiting() && !PAUSED.load(SeqCst)
}

pub(crate) struct Ownership<D> {
    slot: Option<Arc<SharedOperationSlot>>,
    driver: Option<D>,
}

pub(crate) fn ownership(slot: Option<Arc<SharedOperationSlot>>) -> Ownership<impl Drop + Send> {
    let driver = slot.as_ref().map(|slot| slot.driver());
    Ownership { slot, driver }
}

// Publish to the event loop only after native completion and settlement.
pub(crate) trait Publish {
    fn publish(self);
}
impl Publish for () {
    fn publish(self) {}
}

// The task owns the fault callback even before its first poll. Once pinned,
// the release guard destroys the future in place on cancellation as well.
struct Task<F, H: FnOnce(), D> {
    driver: Option<D>,
    future: Option<F>,
    slot: Option<Arc<SharedOperationSlot>>,
    failed: Option<H>,
}

impl<F, H: FnOnce(), D> Task<F, H, D> {
    fn release(&mut self) -> bool {
        let driver = self.driver.take();
        catch_unwind(AssertUnwindSafe(|| drop(driver))).is_ok()
    }

    fn fault(&mut self) {
        if let Some(failed) = self.failed.take() {
            if let Some(slot) = &self.slot {
                let _ = catch_unwind(AssertUnwindSafe(|| slot.retire_failed()));
            }
            self.release();
            let _ = catch_unwind(AssertUnwindSafe(failed));
        }
    }

    async fn run<P: Publish>(mut self, complete: impl FnOnce(F::Output) -> P)
    where
        F: Future,
    {
        let future = pin!(self.future.take());
        let mut guard = Release {
            task: &mut self,
            future,
        };
        let result = poll_fn(|cx| {
            let Some(future) = guard.future.as_mut().as_pin_mut() else {
                return Poll::Ready(None);
            };
            let Ok(polled) = catch_unwind(AssertUnwindSafe(|| future.poll(cx))) else {
                return Poll::Ready(None);
            };
            let output = std::task::ready!(polled);
            let released = catch_unwind(AssertUnwindSafe(|| guard.future.set(None)));
            Poll::Ready(released.ok().map(|()| output))
        })
        .await;
        if let Some(output) = result
            && let Ok(publication) = catch_unwind(AssertUnwindSafe(|| complete(output)))
            && guard.task.release()
            && catch_unwind(AssertUnwindSafe(|| publication.publish())).is_ok()
        {
            guard.task.failed = None;
        } else {
            guard.task.fault();
        }
    }
}

struct Release<'a, F, H: FnOnce(), D> {
    task: &'a mut Task<F, H, D>,
    future: Pin<&'a mut Option<F>>,
}

impl<F, H: FnOnce(), D> Drop for Release<'_, F, H, D> {
    fn drop(&mut self) {
        if self.future.is_some()
            && catch_unwind(AssertUnwindSafe(|| self.future.set(None))).is_err()
        {
            self.task.fault();
        }
    }
}

impl<F, H: FnOnce(), D> Drop for Task<F, H, D> {
    fn drop(&mut self) {
        let future = self.future.take();
        if catch_unwind(AssertUnwindSafe(|| drop(future))).is_err() || !self.release() {
            self.fault();
        }
    }
}

impl Drop for PidRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self
            .runtime
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            if self.pid != id() {
                std::mem::forget(runtime);
            } else {
                runtime.shutdown_background();
            }
        }
    }
}

fn unavailable() -> PyErr {
    Python::attach(|py| {
        crate::errors::builtin_message::<PyRuntimeError>(py, "async runtime unavailable")
    })
}
fn check_open() -> PyResult<()> {
    if is_exiting() || PAUSED.load(SeqCst) {
        Err(unavailable())
    } else {
        Ok(())
    }
}

pub(crate) fn is_exiting() -> bool {
    EXITING.load(SeqCst)
}
pub(crate) fn current_generation() -> u64 {
    GENERATION.load(SeqCst)
}
#[cfg(feature = "internal-probes")]
pub(crate) fn origin_pid() -> Option<u32> {
    CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|rt| rt.pid)
}

pub(crate) fn current_blocking_gate() -> Option<Arc<AsyncBlockingGate>> {
    current().map(|rt| rt.gate.clone())
}

pub(crate) fn current() -> Option<Arc<PidRuntime>> {
    CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .filter(|rt| rt.pid == id() && open())
        .cloned()
}

fn parallelism() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

pub(crate) fn ensure_runtime(py: Python<'_>) -> PyResult<Arc<PidRuntime>> {
    {
        let current = CURRENT.read().map_err(|poison| {
            drop(poison);
            internal(py)
        })?;
        if let Some(rt) = current.as_ref().filter(|rt| rt.pid == id() && open()) {
            return Ok(rt.clone());
        }
    }
    check_open()?;
    install_callbacks(py)?;
    let mut slot = CURRENT.write().map_err(|poison| {
        drop(poison);
        internal(py)
    })?;
    if !open() {
        drop(slot);
        return Err(unavailable());
    }
    if let Some(old) = slot.take() {
        if old.pid == id() {
            *slot = Some(old.clone());
            return Ok(old);
        }
        std::mem::forget(old);
        match TRANSPORTS.lock() {
            Ok(mut transports) => *transports = WeakRegistry::new(),
            Err(poison) => {
                drop(poison);
                drop(slot);
                return Err(internal(py));
            }
        }
    }
    let workers = match parallelism() {
        n @ 1..=3 => n,
        n => (n / 2).clamp(2, 8),
    };
    let runtime = Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(BLOCKING + NOTIFY_BLOCKING)
        .thread_name("sqlaero-async")
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            drop(slot);
            return Err(crate::errors::io_error(py, &error));
        }
    };
    let rt = Arc::new(PidRuntime {
        pid: id(),
        workers,
        gate: Arc::new(AsyncBlockingGate::new(BLOCKING)),
        notices: Arc::new(tokio::sync::Semaphore::new(NOTIFY_BLOCKING)),
        runtime: Mutex::new(Some(runtime)),
    });
    GENERATION.fetch_add(1, SeqCst);
    *slot = Some(rt.clone());
    Ok(rt)
}

static INSTALLED: AtomicBool = AtomicBool::new(false);

fn install_callbacks(py: Python<'_>) -> PyResult<()> {
    if INSTALLED.load(SeqCst) {
        return Ok(());
    }
    // A finder may itself request an executor while resolving our imports.
    thread_local! { static INSTALLING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
    if INSTALLING.replace(true) {
        return Err(unavailable());
    }
    let result = register_callbacks(py);
    INSTALLING.set(false);
    result
}

fn register_callbacks(py: Python<'_>) -> PyResult<()> {
    static BUSY: Mutex<bool> = Mutex::new(false);
    static FINISHED: Condvar = Condvar::new();
    struct Registration;
    impl Drop for Registration {
        fn drop(&mut self) {
            *lock(&BUSY) = false;
            FINISHED.notify_all();
        }
    }
    #[cfg(unix)]
    static FORK_INSTALLED: AtomicBool = AtomicBool::new(false);

    // A competing caller may hold the import lock inside a meta path finder.
    // Resolve both builtins and prepare their arguments before serializing.
    #[cfg(unix)]
    let fork = if FORK_INSTALLED.load(SeqCst) {
        None
    } else {
        let register = py
            .import("os")?
            .getattr("register_at_fork")?
            .cast_into::<PyCFunction>()?;
        let kwargs = dict_new(py)?;
        kwargs.set_item("before", wrap_pyfunction!(before_fork, py)?)?;
        kwargs.set_item("after_in_parent", wrap_pyfunction!(after_parent, py)?)?;
        kwargs.set_item("after_in_child", wrap_pyfunction!(after_child, py)?)?;
        Some((register, kwargs))
    };
    let register_exit = py
        .import("atexit")?
        .getattr("register")?
        .cast_into::<PyCFunction>()?;
    let exit_callback = wrap_pyfunction!(shutdown, py)?;

    // Reserve the installation, then release the mutex before Python runs.
    // A contender must also release its interpreter attachment while waiting.
    let _registration = py
        .detach(|| {
            let mut busy = FINISHED
                .wait_while(BUSY.lock().map_err(|_| ())?, |busy| *busy)
                .map_err(|_| ())?;
            *busy = true;
            Ok(Registration)
        })
        .map_err(|()| internal(py))?;
    if INSTALLED.load(SeqCst) {
        return Ok(());
    }
    #[cfg(unix)]
    if let Some((register, kwargs)) = &fork
        && !FORK_INSTALLED.load(SeqCst)
    {
        register.call((), Some(kwargs))?;
        // Keep this success across a failed exit registration.
        FORK_INSTALLED.store(true, SeqCst);
    }
    register_exit.call1((&exit_callback,))?;
    INSTALLED.store(true, SeqCst);
    Ok(())
}

/// A stable owner must retire its own failed socket and skip already detached sockets.
pub(crate) trait ForkTransport: Send + Sync {
    #[cfg(unix)]
    fn detach_to_std(&self) -> bool;

    /// Drop only the child's descriptor, without shutdown or protocol traffic.
    #[cfg(unix)]
    fn retire_in_child(&self);
}

pub(crate) fn register_transport(py: Python<'_>, entry: Weak<dyn ForkTransport>) -> PyResult<()> {
    let mut entries = TRANSPORTS.lock().map_err(|poison| {
        drop(poison);
        internal(py)
    })?;
    if !open() {
        drop(entries);
        return Err(unavailable());
    }
    if entries.insert(entry).is_err() {
        drop(entries);
        return Err(memory_error(py));
    }
    Ok(())
}

fn stop_runtime() {
    let old = CURRENT
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(rt) = old {
        if rt.pid != id() {
            std::mem::forget(rt);
            return;
        }
        let runtime = lock(&rt.runtime).take();
        if let Some(runtime) = runtime {
            runtime.shutdown_timeout(TIMEOUT);
        }
    }
}

#[cfg(unix)]
#[pyfunction]
fn before_fork(py: Python<'_>) {
    PAUSED.store(true, SeqCst);
    py.detach(|| {
        let mut snapshot = lock(&TRANSPORTS).take();
        snapshot.retain(|weak| weak.upgrade().is_some_and(|entry| entry.detach_to_std()));
        lock(&TRANSPORTS).entries = snapshot;
        stop_runtime();
    });
}

#[cfg(unix)]
#[pyfunction]
fn after_parent() {
    PAUSED.store(false, SeqCst);
}

#[cfg(unix)]
#[pyfunction]
fn after_child() {
    stop_runtime();
    let snapshot = lock(&TRANSPORTS).take();
    for entry in snapshot.into_iter().filter_map(|weak| weak.upgrade()) {
        entry.retire_in_child();
    }
    NOTIFYING.store(0, SeqCst);
    PAUSED.store(false, SeqCst);
}

pub(crate) fn register_exit_hook(py: Python<'_>, hook: fn()) -> PyResult<()> {
    let mut hooks = EXIT_HOOKS.lock().map_err(|poison| {
        drop(poison);
        internal(py)
    })?;
    if !open() {
        drop(hooks);
        return Err(unavailable());
    }
    if hooks.try_reserve(1).is_err() {
        drop(hooks);
        return Err(memory_error(py));
    }
    hooks.push(hook);
    Ok(())
}

pub(crate) struct NotifyGuard(u32);
impl Drop for NotifyGuard {
    fn drop(&mut self) {
        if self.0 == id() && NOTIFYING.fetch_sub(1, SeqCst) == 1 && is_exiting() {
            // Synchronize with the predicate check before the waiter sleeps.
            let _guard = lock(&DRAIN_LOCK);
            DRAINED.notify_all();
        }
    }
}

pub(crate) fn try_enter_notify() -> Option<NotifyGuard> {
    NOTIFYING.fetch_add(1, SeqCst);
    let guard = NotifyGuard(id());
    open().then_some(guard)
}

#[pyfunction]
fn shutdown(py: Python<'_>) {
    if EXITING.swap(true, SeqCst) {
        return;
    }
    let hooks = std::mem::take(&mut *lock(&EXIT_HOOKS));
    for hook in hooks {
        hook();
    }
    py.detach(|| {
        let drained = DRAINED.wait_while(lock(&DRAIN_LOCK), |_| NOTIFYING.load(SeqCst) != 0);
        drop(drained);
        stop_runtime();
    });
}

#[pyfunction]
pub(super) fn _async_runtime_info(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let info = dict_new(py)?;
    let (pid, workers, generation) = {
        let slot = CURRENT.read().map_err(|poison| {
            drop(poison);
            internal(py)
        })?;
        (
            slot.as_ref().map(|rt| rt.pid),
            slot.as_ref().map(|rt| rt.workers),
            current_generation(),
        )
    };
    let count = TRANSPORTS
        .lock()
        .map_err(|poison| {
            drop(poison);
            internal(py)
        })?
        .entries
        .iter()
        .filter(|weak| weak.strong_count() != 0)
        .count();
    info.set_item("initialized", pid.is_some())?;
    info.set_item("origin_pid", pid)?;
    info.set_item("current_pid", id())?;
    info.set_item("worker_threads", workers)?;
    info.set_item("generation", generation)?;
    info.set_item("exiting", is_exiting())?;
    info.set_item("registered_transports", count)?;
    info.set_item("blocking_total_permits", workers.map(|_| BLOCKING))?;
    info.set_item("blocking_file_permits", workers.map(|_| 8))?;
    Ok(info)
}

#[cfg(feature = "internal-probes")]
pub(super) use probe::{_async_exit_test, _async_loopback, _async_start};

#[cfg(test)]
#[path = "async_fault_tests.rs"]
pub(crate) mod fault_tests;

#[test]
fn registry_reclaims_dead_slots() -> Result<(), std::collections::TryReserveError> {
    let mut registry = WeakRegistry::new();
    let live = Arc::new(());
    let burst = Arc::new(());
    for _ in 0..512 {
        registry.insert(Arc::downgrade(&burst))?;
    }
    let peak = registry.entries.capacity();
    drop(burst);
    registry.insert(Arc::downgrade(&live))?;
    assert_eq!(registry.entries.len(), 512 - 8 + 1);
    for _ in 1..96 {
        registry.insert(Arc::downgrade(&live))?;
    }
    assert!(registry.entries.capacity() < peak);
    let entries = registry.take();
    assert_eq!(entries.len(), 96);
    assert!(
        entries
            .iter()
            .all(|weak| weak.ptr_eq(&Arc::downgrade(&live)))
    );
    Ok(())
}
