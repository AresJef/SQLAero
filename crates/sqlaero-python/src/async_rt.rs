#![deny(unsafe_code)]
//! Process-local executor. Only operation windows may retain a generation.

mod probe;

use crate::{errors::memory_error, py_util::dict_new};
use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    sync::MutexExt,
    types::{PyCFunction, PyDict},
};
use sqlaero_core::transport::asynchronous::AsyncBlockingGate;
use std::process::id;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};

const BLOCKING: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(2);
static CURRENT: RwLock<Option<Arc<PidRuntime>>> = RwLock::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static PAUSED: AtomicBool = AtomicBool::new(false);
static EXITING: AtomicBool = AtomicBool::new(false);
static NOTIFYING: AtomicUsize = AtomicUsize::new(0);
static DRAIN_LOCK: Mutex<()> = Mutex::new(());
static DRAINED: Condvar = Condvar::new();
static TRANSPORTS: Mutex<Vec<Weak<dyn ForkTransport>>> = Mutex::new(Vec::new());
static EXIT_HOOKS: Mutex<Vec<fn()>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct PidRuntime {
    pid: u32,
    workers: usize,
    gate: Arc<AsyncBlockingGate>,
    runtime: Mutex<Option<Runtime>>,
}

impl PidRuntime {
    pub(crate) fn reattach(
        &self,
        connection: &sqlaero_core::session::shared::Connection,
    ) -> PyResult<()> {
        let runtime = lock(&self.runtime);
        let _entered = runtime.as_ref().ok_or_else(unavailable)?.enter();
        connection.reattach_tokio().map_err(|_| unavailable())
    }

    pub(crate) fn spawn<F>(&self, task: F) -> PyResult<tokio::task::JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if self.pid != id() {
            return Err(unavailable());
        }
        let runtime = lock(&self.runtime);
        check_open()?;
        Ok(runtime.as_ref().ok_or_else(unavailable)?.spawn(task))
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
    PyRuntimeError::new_err("async runtime unavailable")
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
pub(crate) fn origin_pid() -> Option<u32> {
    CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|rt| rt.pid)
}

pub(crate) fn current_blocking_gate() -> Option<Arc<AsyncBlockingGate>> {
    let slot = CURRENT.read().unwrap_or_else(PoisonError::into_inner);
    slot.as_ref()
        .filter(|rt| rt.pid == id() && check_open().is_ok())
        .map(|rt| rt.gate.clone())
}

fn parallelism() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

pub(crate) fn ensure_runtime(py: Python<'_>) -> PyResult<Arc<PidRuntime>> {
    {
        let slot = CURRENT.read().unwrap_or_else(PoisonError::into_inner);
        check_open()?;
        if let Some(rt) = slot.as_ref().filter(|rt| rt.pid == id()) {
            return Ok(rt.clone());
        }
    }
    install_callbacks(py)?;
    let mut slot = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    check_open()?;
    if let Some(old) = slot.take() {
        if old.pid == id() {
            *slot = Some(old.clone());
            return Ok(old);
        }
        std::mem::forget(old);
        lock(&TRANSPORTS).clear();
    }
    let workers = match parallelism() {
        n @ 1..=3 => n,
        n => (n / 2).clamp(2, 8),
    };
    let runtime = Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(BLOCKING)
        .thread_name("sqlaero-async")
        .enable_all()
        .build()?;
    let rt = Arc::new(PidRuntime {
        pid: id(),
        workers,
        gate: Arc::new(AsyncBlockingGate::new(BLOCKING)),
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
    static INSTALL_LOCK: Mutex<()> = Mutex::new(());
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

    let _guard = INSTALL_LOCK
        .lock_py_attached(py)
        .unwrap_or_else(PoisonError::into_inner);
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
    let mut entries = lock(&TRANSPORTS);
    check_open()?;
    if entries.len() == entries.capacity() {
        entries.retain(|weak| weak.strong_count() != 0);
    }
    if entries.try_reserve(1).is_err() {
        drop(entries);
        return Err(memory_error(py));
    }
    entries.push(entry);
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
        let mut snapshot = std::mem::take(&mut *lock(&TRANSPORTS));
        snapshot.retain(|weak| weak.upgrade().is_some_and(|entry| entry.detach_to_std()));
        *lock(&TRANSPORTS) = snapshot;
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
    let snapshot = std::mem::take(&mut *lock(&TRANSPORTS));
    for entry in snapshot.into_iter().filter_map(|weak| weak.upgrade()) {
        entry.retire_in_child();
    }
    NOTIFYING.store(0, SeqCst);
    PAUSED.store(false, SeqCst);
}

pub(crate) fn register_exit_hook(py: Python<'_>, hook: fn()) -> PyResult<()> {
    let mut hooks = lock(&EXIT_HOOKS);
    check_open()?;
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
    check_open().is_ok().then_some(guard)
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
        let slot = CURRENT.read().unwrap_or_else(PoisonError::into_inner);
        (
            slot.as_ref().map(|rt| rt.pid),
            slot.as_ref().map(|rt| rt.workers),
            current_generation(),
        )
    };
    let count = lock(&TRANSPORTS)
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

pub(super) use probe::{_async_exit_test, _async_loopback, _async_start};
