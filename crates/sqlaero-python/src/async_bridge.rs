#![deny(unsafe_code)]
//! Loop-owned inputs and delivery. Only native requests enter the reactor.
#[cfg(feature = "internal-probes")]
mod wire;

use crate::async_connection::{Delivery, Job, Registration};
use crate::{
    async_rt, errors,
    providers::{ImportKeys, loaded_module, module_dict, provider_key},
    py_util::once_try_init,
};
#[cfg(feature = "internal-probes")]
use crate::{
    reader::{OwnedOperation, Reader},
    target::mysql::binding::{Planner, Request},
};
use pyo3::{
    class::{PyTraverseError, PyVisit},
    exceptions::{PyRuntimeError, PyRuntimeWarning, PyTypeError},
    prelude::*,
    types::{PyString, PyWeakrefMethods, PyWeakrefReference},
};
use smallvec::SmallVec;
#[cfg(feature = "internal-probes")]
use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
use sqlaero_core::{
    error::ClientErrorCode, session::shared::SharedOperationSlot,
    transport::asynchronous::CancelGate,
};
#[cfg(feature = "internal-probes")]
use std::time::Duration;
use std::{
    process::id,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};
#[cfg(feature = "internal-probes")]
use wire::{Peer, Work};

/// Resolve the current bridge without retaining the module or its hooks.
pub(crate) fn module(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    const NAME: &str = "sqlaero._async_bridge";
    static KEYS: OnceLock<(Py<PyString>, ImportKeys)> = OnceLock::new();
    let (name, keys) = once_try_init(&KEYS, || {
        Ok((provider_key(py, NAME.as_bytes())?, ImportKeys::new(py)?))
    })?;
    let modules = module_dict(py);
    if keys.public_imports(&modules)?
        && let Some(module) = loaded_module(&modules, name.bind(py))?
        && !keys.initializing(&module)?
        // A spec descriptor can replace the public table or its entry.
        && keys.public_imports(&modules)?
        && modules.get_item(name.bind(py))?.is_some_and(|current| current.is(&module))
    {
        return Ok(module);
    }
    py.import(name.bind(py))
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}
fn invalid(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyRuntimeError>(py, "inactive asynchronous operation")
}
fn wrong_loop(py: Python<'_>) -> PyErr {
    errors::client(
        py,
        ClientErrorCode::AsyncEventLoop,
        "operation requires the original running event loop and process",
    )
}

fn running(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    static GET: OnceLock<Py<PyAny>> = OnceLock::new();
    let get = once_try_init(&GET, || {
        Ok(py
            .import(PyString::from_bytes(py, b"_asyncio")?)?
            .getattr(PyString::from_bytes(py, b"get_running_loop")?)?
            .unbind())
    })?;
    get.bind(py).call0().map_err(|error| {
        if error.is_instance_of::<PyRuntimeError>(py) {
            wrong_loop(py)
        } else {
            error
        }
    })
}

enum Reference {
    Weak(Py<PyWeakrefReference>),
    Strong(Py<PyAny>),
}

/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<AcquireStep>(py)?;
    crate::class_type::<Drain>(py)?;
    crate::class_type::<RetryWake>(py)?;
    crate::class_type::<Confirm>(py)?;
    crate::class_type::<Posted>(py)?;
    #[cfg(feature = "internal-probes")]
    crate::class_type::<Packet>(py)?;
    Ok(())
}

#[pyclass(frozen, name = "_BoundLoop", module = "sqlaero._sqlaero")]
pub(crate) struct BoundLoop {
    pid: u32,
    reference: Mutex<Option<Reference>>,
    pub(crate) notifications: Option<Arc<Notifications>>,
    pub(crate) pooled: Option<Weak<Registration>>,
}

impl BoundLoop {
    pub(crate) fn pool(py: Python<'_>) -> PyResult<Self> {
        let mut owner = Self::new(py)?;
        // Loops without weak reference support retain individual posting.
        if let Some(Reference::Weak(reference)) = owner
            .reference
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
        {
            owner.notifications = Some(Arc::new(Notifications {
                pid: owner.pid,
                event_loop: reference.clone_ref(py),
                pending: Mutex::default(),
            }));
        }
        Ok(owner)
    }

    fn check_owner(
        &self,
        py: Python<'_>,
        #[cfg(feature = "internal-probes")] peer: Option<&Peer>,
    ) -> PyResult<()> {
        if self.pid != id() {
            #[cfg(feature = "internal-probes")]
            if let Some(peer) = peer {
                peer.close();
            }
            return Err(wrong_loop(py));
        }
        let current = running(py)?;
        let reference = lock(&self.reference).as_ref().map(|entry| match entry {
            Reference::Strong(value) => Reference::Strong(value.clone_ref(py)),
            Reference::Weak(value) => Reference::Weak(value.clone_ref(py)),
        });
        let matches = match &reference {
            Some(Reference::Strong(value)) => current.is(value),
            Some(Reference::Weak(value)) => value
                .bind(py)
                .upgrade()
                .is_some_and(|owner| current.is(owner)),
            None => false,
        };
        if matches { Ok(()) } else { Err(wrong_loop(py)) }
    }
}

#[pymethods]
impl BoundLoop {
    #[new]
    pub(crate) fn new(py: Python<'_>) -> PyResult<Self> {
        let current = running(py)?;
        let reference = match PyWeakrefReference::new(&current) {
            Ok(value) => Reference::Weak(value.unbind()),
            Err(error) if error.is_instance_of::<PyTypeError>(py) => {
                Reference::Strong(current.unbind())
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            pid: id(),
            reference: Mutex::new(Some(reference)),
            notifications: None,
            pooled: None,
        })
    }
    pub(crate) fn check(&self, py: Python<'_>) -> PyResult<()> {
        self.check_owner(
            py,
            #[cfg(feature = "internal-probes")]
            None,
        )
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        match &*lock(&self.reference) {
            Some(Reference::Strong(value)) => visit.call(value),
            Some(Reference::Weak(value)) => visit.call(value),
            None => Ok(()),
        }
    }
    pub(crate) fn __clear__(&self) {
        let old = lock(&self.reference).take();
        drop(old);
    }
}

/// Single-use connection acquisition by await or async context entry.
#[pyclass(frozen, name = "_AsyncAcquire", module = "sqlaero._sqlaero")]
pub(crate) struct Acquire {
    consumed: AtomicBool,
    factory: Mutex<Option<Py<PyAny>>>,
    resource: Mutex<Option<Py<PyAny>>>,
}
impl Acquire {
    fn consume(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if self.consumed.swap(true, SeqCst) {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "acquisition already consumed",
            ));
        }
        let factory = lock(&self.factory).take();
        factory.ok_or_else(|| invalid(py))
    }
}
impl Drop for Acquire {
    fn drop(&mut self) {
        if !self.consumed.load(SeqCst) && !async_rt::is_exiting() {
            Python::try_attach(|py| {
                if !async_rt::is_exiting() {
                    let _ = PyErr::warn(
                        py,
                        &py.get_type::<PyRuntimeWarning>(),
                        c"unconsumed asynchronous acquisition",
                        1,
                    );
                }
            });
        }
    }
}
#[pymethods]
impl Acquire {
    #[new]
    pub(crate) fn new(factory: Py<PyAny>) -> Self {
        Self {
            consumed: AtomicBool::new(false),
            factory: Mutex::new(Some(factory)),
            resource: Mutex::default(),
        }
    }
    fn __await__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        acquire(self.consume(py)?.bind(py))?.call_method0(PyString::from_bytes(py, b"__await__")?)
    }
    /// Acquire a connection once and retain it for context exit.
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        Acquisition {
            owner: slf.clone().unbind(),
            enter: true,
            exit: None,
            closing: None,
        }
        .drive(py)
    }
    fn claim(&self, resource: Py<PyAny>) {
        let old = lock(&self.resource).replace(resource);
        drop(old);
    }
    /// Close or return the acquired connection without suppressing the primary exception.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        traceback: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = (typ, traceback);
        Acquisition {
            owner: slf.clone().unbind(),
            enter: false,
            exit: Some(value.clone().unbind()),
            closing: None,
        }
        .drive(slf.py())
        .inspect_err(|_| {
            if let Ok(resource) = slf.get().release(slf.py())
                && let Ok(conn) =
                    resource.cast_bound::<crate::async_connection::AsyncConnection>(slf.py())
            {
                conn.get().abandon(false);
            }
        })
    }
    fn release(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let resource = lock(&self.resource).as_ref().map(|peer| peer.clone_ref(py));
        let resource = resource.ok_or_else(|| invalid(py))?;
        if let Ok(conn) = resource.cast_bound::<crate::async_connection::AsyncConnection>(py) {
            conn.get().check(py)?;
        } else {
            #[cfg(feature = "internal-probes")]
            resource.cast_bound::<Client>(py)?.get().check(py)?;
            #[cfg(not(feature = "internal-probes"))]
            return Err(invalid(py));
        }
        let claimed = lock(&self.resource).take_if(|peer| peer.is(&resource));
        claimed.ok_or_else(|| invalid(py))
    }
    fn __repr__(&self) -> &'static str {
        "_AsyncAcquire(...)"
    }
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "_AsyncAcquire objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&*lock(&self.factory))?;
        visit.call(&*lock(&self.resource))
    }
    fn __clear__(&self) {
        let factory = lock(&self.factory).take();
        let resource = lock(&self.resource).take();
        drop((factory, resource));
    }
}

#[cfg(feature = "internal-probes")]
#[pyclass(module = "sqlaero._sqlaero")]
pub(crate) struct Packet {
    request: Option<Request>,
    budget: Option<IoBudget>,
}
#[cfg(feature = "internal-probes")]
impl Packet {
    pub(crate) fn new(request: Request, outer: &IoBudget, py: Python<'_>) -> PyResult<Self> {
        let mut budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
        budget
            .cap_total(outer)
            .map_err(|e| errors::timeout(py, e))?;
        Ok(Self {
            request: Some(request),
            budget: Some(budget),
        })
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Phase {
    PendingAttach,
    Running,
    Confirmed,
    Notified,
    Delivered,
    Revoked,
}

enum Task {
    #[cfg(feature = "internal-probes")]
    Probe(Box<Work>, Box<Option<wire::Outcome>>),
    Session(Job),
}
enum Outcome {
    Fault,
    #[cfg(feature = "internal-probes")]
    Probe(Box<Option<wire::Outcome>>),
    Session(Delivery),
}
// The pool flow owns its ticket and exposes any Python edges to GC. The
// operation may withdraw that ticket only until the loop acknowledges it.
pub(crate) trait Settlement: Send + Sync + 'static {
    fn abandon(&self, session: Option<&Registration>);
    fn cancel_pending(&self, session: Option<&Registration>) {
        self.abandon(session);
    }
}

struct State {
    settlement: Option<Weak<dyn Settlement>>,
    phase: Phase,
    generation: u64,
    slot: Option<Arc<SharedOperationSlot>>,
    abort: Option<tokio::task::AbortHandle>,
    outcome: Option<Outcome>,
    waiter: Option<Waiter>,
}

pub(crate) type Waiter = Arc<Py<PyWeakrefReference>>;

pub(crate) trait Wake: Send + Sync + 'static {
    fn pid(&self) -> u32;
    fn pending(&self) -> Option<Waiter>;
    fn confirm(&self) -> Option<u64>;
    fn revoke_confirmation(&self, generation: u64) -> bool;
    fn abandon(&self);
    fn fault(self: Arc<Self>);
    fn shutdown(&self);
}

// Preserve the bound _wake callback, including custom loop and local stack
// checks. Its call to set_result is the loop's acknowledgement boundary.
#[pyclass(frozen)]
struct Confirm(Weak<dyn Wake>);

#[pymethods]
impl Confirm {
    fn __call__(&self, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let py = value.py();
        let Some(target) = self.0.upgrade() else {
            return Ok(());
        };
        if target.pid() != id() || async_rt::is_exiting() {
            return Ok(());
        }
        let Some(waiter) = target.pending().and_then(|weak| weak.bind(py).upgrade()) else {
            return Ok(());
        };
        let methods = WakeMethods::get(py)?;
        if !running(py)?.is(waiter.call_method0(methods.get_loop.bind(py))?) {
            return Err(wrong_loop(py));
        }
        let setter = waiter.get_type().getattr(methods.set_result.bind(py))?;
        if let Some(generation) = target.confirm()
            && let Err(error) = setter.call1((&waiter, value))
        {
            // A setter may raise after completing the Future. Only the original
            // tentative acknowledgement can be rolled back.
            match methods.done(&waiter) {
                Ok(true) => {}
                Ok(false) => {
                    target.revoke_confirmation(generation);
                }
                Err(check) => {
                    if target.revoke_confirmation(generation) {
                        target.abandon();
                    }
                    return Err(check);
                }
            }
            return Err(error);
        }
        Ok(())
    }
}

pub(crate) fn bind_waiter(future: &Bound<'_, PyAny>, target: &Arc<impl Wake>) -> PyResult<Waiter> {
    let weak = Arc::new(PyWeakrefReference::new(future)?.unbind());
    let confirm = Confirm(Arc::downgrade(target) as Weak<dyn Wake>);
    let py = future.py();
    future.setattr(
        WakeMethods::get(py)?.set_result.bind(py),
        crate::py_util::py_new(py, confirm)?,
    )?;
    Ok(weak)
}

// Resolve the base descriptors before publishing a waiter. In particular,
// checking a tentative confirmation must not allocate a Python method name.
struct WakeMethods {
    get_loop: Py<PyString>,
    set_result: Py<PyString>,
    done: Py<PyAny>,
    set_exception: Py<PyAny>,
}

impl WakeMethods {
    fn get(py: Python<'_>) -> PyResult<&'static Self> {
        static METHODS: OnceLock<WakeMethods> = OnceLock::new();
        once_try_init(&METHODS, || {
            let base = py
                .import(PyString::from_bytes(py, b"_asyncio")?)?
                .getattr(PyString::from_bytes(py, b"Future")?)?;
            Ok(Self {
                get_loop: PyString::from_bytes(py, b"get_loop")?.unbind(),
                set_result: PyString::from_bytes(py, b"set_result")?.unbind(),
                done: base.getattr(PyString::from_bytes(py, b"done")?)?.unbind(),
                set_exception: base
                    .getattr(PyString::from_bytes(py, b"set_exception")?)?
                    .unbind(),
            })
        })
    }

    fn done(&self, waiter: &Bound<'_, PyAny>) -> PyResult<bool> {
        self.done.bind(waiter.py()).call1((waiter,))?.is_truthy()
    }
}

const RETRIES: u8 = 3;

// Each accepted callback owns just one pending result. A scheduler may
// enqueue it and then raise, or even execute it before returning.
#[pyclass(frozen, module = "sqlaero._sqlaero")]
struct RetryWake {
    target: Weak<dyn Wake>,
    remaining: u8,
    consumed: AtomicBool,
}

impl RetryWake {
    fn schedule(
        target: Weak<dyn Wake>,
        remaining: u8,
        post: &Bound<'_, PyAny>,
        waiter: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let py = post.py();
        let callback = crate::py_util::py_new(
            py,
            Self {
                target,
                remaining,
                consumed: AtomicBool::new(true),
            },
        )?;
        callback.get().consumed.store(false, SeqCst);
        match post.call1((&callback,)) {
            Ok(handle) => {
                // Custom loops may retain a copy after dropping the Handle.
                if let Ok(observer) = crate::py_util::py_new(py, Posted(callback))
                    && let Ok(watch) = PyWeakrefReference::new_with(&handle, observer)
                    && let Ok(name) = PyString::from_bytes(py, b"_posted_wake")
                {
                    let _ = waiter.setattr(name, watch);
                }
                Ok(())
            }
            Err(error) if !callback.get().consumed.swap(true, SeqCst) => Err(error),
            Err(_) => Ok(()),
        }
    }

    fn discard(&self) {
        if let Some(target) = self.target.upgrade()
            && target.pid() == id()
            && !self.consumed.swap(true, SeqCst)
            && target.pending().is_some()
        {
            target.abandon();
        }
    }
}

impl Drop for RetryWake {
    fn drop(&mut self) {
        self.discard();
    }
}

#[pymethods]
impl RetryWake {
    fn __call__(&self, py: Python<'_>) -> PyResult<()> {
        let Some(target) = self.target.upgrade() else {
            return Ok(());
        };
        if target.pid() != id() || self.consumed.swap(true, SeqCst) {
            return Ok(());
        }
        dispatch(py, &target, None, self.remaining)
    }
}

// Once the callback has been consumed its Drop can no longer help. Keep the
// pending ticket covered through owner checks, Python calls and re-posting.
struct PendingWake<'a>(Option<&'a dyn Wake>);

impl Drop for PendingWake<'_> {
    fn drop(&mut self) {
        if let Some(target) = self.0 {
            target.abandon();
        }
    }
}

fn dispatch(
    py: Python<'_>,
    target: &Arc<dyn Wake>,
    batch_owner: Option<&Bound<'_, PyAny>>,
    remaining: u8,
) -> PyResult<()> {
    let mut guard = PendingWake(Some(target.as_ref()));
    let Some(waiter) = target.pending().and_then(|weak| weak.bind(py).upgrade()) else {
        return Ok(());
    };
    let methods = WakeMethods::get(py)?;
    let current;
    let owner = if let Some(owner) = batch_owner {
        owner
    } else {
        current = running(py)?;
        if !current.is(waiter.call_method0(methods.get_loop.bind(py))?) {
            return Err(wrong_loop(py));
        }
        &current
    };
    let wake = PyString::from_bytes(py, b"_wake").and_then(|name| waiter.call_method0(name));
    if let Err(error) = wake {
        error.write_unraisable(py, Some(&waiter));
        if target.pending().is_none() {
            guard.0 = None;
            return Ok(());
        }
        if remaining > 0 {
            let scheduled = PyString::from_bytes(py, b"call_soon")
                .and_then(|name| owner.getattr(name))
                .and_then(|post| {
                    RetryWake::schedule(Arc::downgrade(target), remaining - 1, &post, &waiter)
                });
            match scheduled {
                Ok(()) => {
                    guard.0 = None;
                    return Ok(());
                }
                Err(error) => error.write_unraisable(py, Some(&waiter)),
            }
        }
        if target.pending().is_some() {
            drop(guard);
            if !methods.done(&waiter)? {
                methods
                    .set_exception
                    .bind(py)
                    .call1((&waiter, async_rt::internal(py).into_value(py)))?;
            }
        }
        return Ok(());
    }
    // A custom wake may itself have deferred set_result.
    guard.0 = None;
    Ok(())
}

#[pyclass(frozen)]
struct Posted(Py<RetryWake>);

#[pymethods]
impl Posted {
    fn __call__(&self, py: Python<'_>, _reference: &Bound<'_, PyAny>) {
        let callback = self.0.get();
        if callback.consumed.load(SeqCst) {
            return;
        }
        let Some(target) = callback.target.upgrade() else {
            return;
        };
        if target.pid() != id() {
            return;
        }
        let Some(receiver) = target.pending() else {
            return;
        };
        if receiver.bind(py).upgrade().is_none_or(|waiter| {
            WakeMethods::get(py)
                .and_then(|methods| waiter.call_method0(methods.get_loop.bind(py)))
                .and_then(|owner| owner.call_method0(PyString::from_bytes(py, b"is_closed")?))
                .and_then(|closed| closed.is_truthy())
                .unwrap_or(true)
        }) {
            callback.discard();
        }
    }
}

// None is terminal (lost receiver, closed loop or shutdown). Only a rejected
// post to a live receiver warrants another attempt.
fn post(target: &Arc<impl Wake>, remaining: u8) -> Option<bool> {
    if target.pid() != id() {
        return None;
    }
    let _guard = async_rt::try_enter_notify()?;
    Python::try_attach(|py| {
        if async_rt::is_exiting() {
            return None;
        }
        let waiter = target.pending()?.bind(py).upgrade()?;
        if remaining < RETRIES
            && waiter
                .call_method0(WakeMethods::get(py).ok()?.get_loop.bind(py))
                .ok()?
                .call_method0(PyString::from_bytes(py, b"is_closed").ok()?)
                .ok()?
                .is_truthy()
                .ok()?
        {
            return None;
        }
        let Ok(post) = PyString::from_bytes(py, b"_post").and_then(|name| waiter.getattr(name))
        else {
            return Some(false);
        };
        target.pending()?;
        if async_rt::is_exiting() {
            return None;
        }
        Some(
            RetryWake::schedule(
                Arc::downgrade(target) as Weak<dyn Wake>,
                remaining,
                &post,
                &waiter,
            )
            .is_ok(),
        )
    })
    .flatten()
}

// Runtime shutdown can drop a queued retry or timer without polling it.
pub(crate) struct OnShutdown<T: Wake>(pub(crate) Weak<T>);

impl<T: Wake> Drop for OnShutdown<T> {
    fn drop(&mut self) {
        if !async_rt::open()
            && let Some(target) = self.0.upgrade()
            && target.pid() == id()
        {
            target.abandon();
        }
    }
}

pub(crate) fn notify<T: Wake>(target: &Arc<T>, local: Option<Python<'_>>) -> bool {
    if target.pid() != id() || async_rt::is_exiting() {
        return false;
    }
    if let Some(py) = local {
        let Some(waiter) = target.pending().and_then(|weak| weak.bind(py).upgrade()) else {
            return false;
        };
        if PyString::from_bytes(py, b"_wake_local")
            .and_then(|name| waiter.call_method0(name))
            .is_ok()
            || target.pending().is_none()
        {
            return true;
        }
    } else {
        match post(target, RETRIES) {
            Some(true) => return true,
            None => return false,
            Some(false) => {}
        }
    }
    retry_notify(target)
}

fn retry_notify<T: Wake>(target: &Arc<T>) -> bool {
    if target.pending().is_none() {
        return false;
    }
    let Some(runtime) = async_rt::current() else {
        return false;
    };
    let weak = Arc::downgrade(target);
    let fault = weak.clone();
    let shutdown = OnShutdown(weak.clone());
    runtime
        .spawn(
            async_rt::ownership(None),
            async move {
                let _shutdown = shutdown;
                for remaining in (0..RETRIES).rev() {
                    let Some(target) = weak.upgrade() else { return };
                    match post(&target, remaining) {
                        Some(true) => return,
                        Some(false) => {}
                        None => break,
                    }
                    drop(target);
                    tokio::task::yield_now().await;
                }
                if let Some(target) = weak.upgrade() {
                    target.abandon()
                }
            },
            |()| {},
            move || {
                if let Some(target) = fault.upgrade() {
                    target.fault()
                }
            },
        )
        .is_ok()
}

struct Shared {
    pid: u32,
    pooled: Option<Weak<Registration>>,
    state: Mutex<State>,
    cancel: Arc<CancelGate>,
    #[cfg(feature = "internal-probes")]
    peer: Arc<Peer>,
    #[cfg(feature = "internal-probes")]
    revoke_peer: bool,
    settling: Arc<AtomicBool>,
}

static ACTIVE: Mutex<async_rt::WeakRegistry<dyn Wake>> = Mutex::new(async_rt::WeakRegistry::new());

pub(crate) fn register_active(py: Python<'_>, target: &Arc<impl Wake>) -> PyResult<()> {
    static HOOK: OnceLock<()> = OnceLock::new();
    once_try_init(&HOOK, || async_rt::register_exit_hook(py, revoke_all))?;
    let mut active = lock(&ACTIVE);
    if async_rt::is_exiting() {
        drop(active);
        return Err(invalid(py));
    }
    if active
        .insert(Arc::downgrade(target) as Weak<dyn Wake>)
        .is_err()
    {
        drop(active);
        return Err(errors::memory_error(py));
    }
    Ok(())
}

fn revoke_all() {
    let active = lock(&ACTIVE).take();
    for entry in active {
        if let Some(shared) = entry.upgrade() {
            shared.shutdown();
        }
    }
}

// A nonempty queue owns exactly one post. Swap out the whole bounded
// snapshot before waking anyone, so arrivals start a fresh loop turn.
pub(crate) struct Notifications {
    pid: u32,
    event_loop: Py<PyWeakrefReference>,
    pending: Mutex<SmallVec<[Weak<Shared>; 4]>>,
}

impl Notifications {
    fn enqueue(self: &Arc<Self>, shared: &Arc<Shared>) -> bool {
        {
            let mut pending = lock(&self.pending);
            if pending.len() >= 32 || pending.try_reserve(1).is_err() {
                return false;
            }
            pending.push(Arc::downgrade(shared));
            if pending.len() > 1 {
                return true;
            }
        }
        let mut handled = false;
        Python::try_attach(|py| {
            if async_rt::is_exiting() || self.pid != id() {
                return;
            }
            let Some(owner) = self.event_loop.bind(py).upgrade() else {
                return;
            };
            let drain = match crate::py_util::py_new(
                py,
                Drain {
                    queue: self.clone(),
                    consumed: AtomicBool::new(true),
                },
            ) {
                Ok(drain) => drain,
                Err(error) => {
                    handled = true;
                    self.recover(&owner, error, false);
                    return;
                }
            };
            handled = true;
            drain.get().consumed.store(false, SeqCst);
            if let Err(error) = PyString::from_bytes(py, b"call_soon_threadsafe")
                .and_then(|name| owner.call_method1(name, (&drain,)))
            {
                if drain.get().consumed.swap(true, SeqCst) {
                    error.write_unraisable(py, Some(&owner));
                } else {
                    self.recover(&owner, error, true);
                }
            }
        });
        if !handled {
            self.discard();
        }
        true
    }

    fn recover(&self, owner: &Bound<'_, PyAny>, error: PyErr, attempted: bool) {
        let entries = std::mem::take(&mut *lock(&self.pending));
        let py = owner.py();
        // A live custom loop can reject the batch transiently. Transfer each
        // item separately to its original scheduler.
        let open = matches!(
            PyString::from_bytes(py, b"is_closed")
                .and_then(|name| owner.call_method0(name))
                .and_then(|value| value.is_truthy()),
            Ok(false)
        );
        if open {
            error.write_unraisable(py, Some(owner));
        }
        for entry in entries {
            if let Some(shared) = entry.upgrade() {
                if !open || async_rt::is_exiting() {
                    shared.abandon();
                } else if attempted {
                    if !retry_notify(&shared) {
                        shared.abandon();
                    }
                } else {
                    shared.post();
                }
            }
        }
    }

    fn discard(&self) {
        let entries = std::mem::take(&mut *lock(&self.pending));
        for entry in entries {
            if let Some(shared) = entry.upgrade() {
                shared.abandon();
            }
        }
    }
}

#[pyclass(frozen, module = "sqlaero._sqlaero")]
struct Drain {
    queue: Arc<Notifications>,
    consumed: AtomicBool,
}

impl Drain {
    fn discard(&self) {
        if self.queue.pid == id() && !self.consumed.swap(true, SeqCst) {
            self.queue.discard();
        }
    }
}

impl Drop for Drain {
    fn drop(&mut self) {
        // A closed loop may dispose of the Handle without invoking it.
        self.discard();
    }
}

#[pymethods]
impl Drain {
    fn __call__(&self, py: Python<'_>) -> PyResult<()> {
        if self.queue.pid != id() {
            return Err(invalid(py));
        }
        // A custom loop may queue this callback before reporting a failure.
        if self.consumed.swap(true, SeqCst) {
            return Ok(());
        }
        let entries = std::mem::take(&mut *lock(&self.queue.pending));
        let owner = running(py).ok().filter(|current| {
            self.queue
                .event_loop
                .bind(py)
                .upgrade()
                .is_some_and(|owner| current.is(owner))
        });
        for entry in entries {
            let Some(shared) = entry.upgrade() else {
                continue;
            };
            let Some(owner) = &owner else {
                shared.abandon();
                continue;
            };
            let target: Arc<dyn Wake> = shared;
            if let Err(error) = dispatch(py, &target, Some(owner), RETRIES) {
                error.write_unraisable(py, Some(owner));
            }
        }
        owner.map(|_| ()).ok_or_else(|| wrong_loop(py))
    }
}

struct Publication(Weak<Shared>, Option<Arc<Notifications>>);
impl async_rt::Publish for Publication {
    fn publish(self) {
        if let Some(shared) = self.0.upgrade() {
            shared.notify(self.1);
        }
    }
}

// The runtime drops its fault callback after releasing the physical driver,
// including on abort before first poll. A cancelled probe can only decide
// whether its socket is reusable after that handoff.
struct DriverExit {
    shared: Arc<Shared>,
    tracks_ticket: bool,
}
impl Drop for DriverExit {
    fn drop(&mut self) {
        if !self.tracks_ticket {
            return;
        }
        let ticket = {
            let mut state = lock(&self.shared.state);
            if state.phase != Phase::Revoked {
                return;
            }
            state.settlement.take()
        };
        if let Some(ticket) = ticket.and_then(|weak| weak.upgrade()) {
            let registration = self.shared.pooled.as_ref().and_then(Weak::upgrade);
            ticket.cancel_pending(registration.as_deref());
        }
    }
}

enum Release {
    Revoke,
    WaiterCancelled,
    LostWake,
    StopDial,
}

// A warmup reservation can stop its dial without retaining the operation.
pub(crate) struct PendingDial(Weak<Shared>);

impl PendingDial {
    pub(crate) fn stop(self) {
        if let Some(shared) = self.0.upgrade()
            && shared.pid == id()
        {
            shared.release(Release::StopDial);
        }
    }
}

impl Shared {
    fn revoke(&self) {
        self.release(Release::Revoke);
    }
    fn release(&self, reason: Release) {
        let mut state = lock(&self.state);
        if matches!(reason, Release::LostWake) && state.phase != Phase::Confirmed {
            return;
        }
        // Once attached, the slot is immutable. Seal it before publishing
        // revocation, without holding the bridge lock across settlement.
        if matches!(state.phase, Phase::PendingAttach | Phase::Running)
            && let Some(slot) = state.slot.clone()
        {
            drop(state);
            slot.cancel();
            state = lock(&self.state);
        }
        if matches!(state.phase, Phase::Delivered | Phase::Revoked)
            || (matches!(reason, Release::StopDial) && state.phase == Phase::Notified)
        {
            return;
        }
        // A real waiter cancellation cannot depend on another loop turn.
        // Start failures and sibling shutdown keep their original attribution.
        let pending = matches!(reason, Release::WaiterCancelled)
            && matches!(state.phase, Phase::PendingAttach | Phase::Running);
        let withdraw = state.phase == Phase::Confirmed && !matches!(reason, Release::StopDial);
        let defer = pending
            && state.phase == Phase::Running
            && state.slot.is_some()
            && self.settling.load(SeqCst);
        state.phase = Phase::Revoked;
        let settlement = if defer { None } else { state.settlement.take() };
        let abort = state.abort.take();
        let waiter = state.waiter.take();
        let outcome = state.outcome.take();
        drop(state);
        self.cancel.cancel();
        // A confirmed reply can restore its lease, then retire the wire by
        // dropping the last unread response owner. Settle after both drops.
        let unclaimed = outcome.is_some();
        drop((waiter, outcome));
        let registration = self.pooled.as_ref().and_then(Weak::upgrade);
        if (pending || withdraw)
            && let Some(ticket) = settlement.and_then(|weak| weak.upgrade())
        {
            if pending {
                ticket.cancel_pending(registration.as_deref());
            } else {
                ticket.abandon(registration.as_deref());
            }
        } else if unclaimed && let Some(registration) = registration {
            registration.discard_closed(true);
        }
        if let Some(abort) = abort {
            abort.abort();
        }
        #[cfg(feature = "internal-probes")]
        if self.revoke_peer {
            self.peer.close();
        }
    }

    fn complete(&self, outcome: Outcome) {
        {
            let mut state = lock(&self.state);
            if state.phase != Phase::Running {
                return;
            }
            state.phase = Phase::Confirmed;
            state.outcome = Some(outcome);
        }
    }

    fn notify(self: &Arc<Self>, notifications: Option<Arc<Notifications>>) {
        if self.pending().is_none() {
            return;
        }
        let Some(_guard) = async_rt::try_enter_notify() else {
            self.revoke();
            return;
        };
        if notifications.is_some_and(|queue| queue.enqueue(self)) {
            return;
        }
        self.post();
    }

    fn post(self: &Arc<Self>) {
        if !notify(self, None) {
            self.abandon()
        }
    }
}

impl Wake for Shared {
    fn shutdown(&self) {
        self.revoke()
    }
    fn pid(&self) -> u32 {
        self.pid
    }
    fn pending(&self) -> Option<Waiter> {
        let state = lock(&self.state);
        if state.phase != Phase::Confirmed || self.cancel.cancelled() {
            return None;
        }
        state.waiter.clone()
    }
    fn confirm(&self) -> Option<u64> {
        let mut state = lock(&self.state);
        if state.phase != Phase::Confirmed || self.cancel.cancelled() {
            return None;
        }
        state.generation = state.generation.wrapping_add(1);
        state.phase = Phase::Notified;
        Some(state.generation)
    }
    fn revoke_confirmation(&self, generation: u64) -> bool {
        let mut state = lock(&self.state);
        if state.phase != Phase::Notified || state.generation != generation {
            return false;
        }
        state.phase = Phase::Confirmed;
        true
    }
    fn abandon(&self) {
        self.release(Release::LostWake)
    }
    fn fault(self: Arc<Self>) {
        let (slot, old) = {
            let mut state = lock(&self.state);
            if !matches!(state.phase, Phase::Running | Phase::Confirmed) {
                return;
            }
            state.phase = Phase::Running;
            (state.slot.clone(), state.outcome.take())
        };
        if let Some(slot) = slot {
            slot.retire_failed();
        }
        #[cfg(feature = "internal-probes")]
        self.peer.close();
        if let Some(registration) = self.pooled.as_ref().and_then(Weak::upgrade) {
            registration.discard_closed(false);
        }
        drop(old);
        self.complete(Outcome::Fault);
        self.notify(None);
    }
}

// Constructed only after a native maintenance command returned a remote failure.
// Python factory and delivery errors always propagate on the exception channel.
#[pyclass(frozen)]
pub(crate) struct RemoteFailure(pub(crate) Py<PyAny>);
#[pymethods]
impl RemoteFailure {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.0)
    }
}

#[pyclass(frozen, name = "_AsyncOperation", module = "sqlaero._sqlaero")]
pub(crate) struct Operation {
    maintenance: AtomicBool,
    owner: Py<BoundLoop>,
    shared: Arc<Shared>,
    work: Mutex<Option<Task>>,
}
impl Drop for Operation {
    fn drop(&mut self) {
        self.shared.revoke();
    }
}
impl Operation {
    pub(crate) fn pool_maintenance(&self) {
        self.maintenance.store(true, SeqCst);
    }
    fn release(&self, reason: Release) {
        self.shared.release(reason);
        let work = lock(&self.work).take();
        drop(work);
    }
    pub(crate) fn pending_dial(&self) -> PendingDial {
        PendingDial(Arc::downgrade(&self.shared))
    }
    pub(crate) fn on_abandon(&self, ticket: Weak<dyn Settlement>) {
        lock(&self.shared.state).settlement = Some(ticket);
    }
    pub(crate) fn slot(&self) -> Option<Arc<SharedOperationSlot>> {
        lock(&self.shared.state).slot.clone()
    }
    #[cfg(feature = "internal-probes")]
    fn new(
        py: Python<'_>,
        owner: Py<BoundLoop>,
        #[cfg(feature = "internal-probes")] peer: Arc<Peer>,
        mut work: Work,
        #[cfg(feature = "internal-probes")] revoke_peer: bool,
    ) -> PyResult<Self> {
        let settling = Arc::default();
        work.prepare(py, &peer, Arc::clone(&settling))?;
        let task = Task::Probe(
            crate::py_util::boxed(py, work)?,
            crate::py_util::boxed(py, None)?,
        );
        Ok(Self::build(owner, peer, task, revoke_peer, None, settling))
    }
    pub(crate) fn session(
        owner: Py<BoundLoop>,
        job: Job,
        slot: Option<Arc<SharedOperationSlot>>,
        settling: Arc<AtomicBool>,
    ) -> Self {
        Self::build(
            owner,
            #[cfg(feature = "internal-probes")]
            Arc::default(),
            Task::Session(job),
            #[cfg(feature = "internal-probes")]
            false,
            slot,
            settling,
        )
    }
    fn build(
        owner: Py<BoundLoop>,
        #[cfg(feature = "internal-probes")] peer: Arc<Peer>,
        work: Task,
        #[cfg(feature = "internal-probes")] revoke_peer: bool,
        slot: Option<Arc<SharedOperationSlot>>,
        settling: Arc<AtomicBool>,
    ) -> Self {
        let pooled = owner.get().pooled.clone();
        Self {
            owner,
            shared: Arc::new(Shared {
                pid: id(),
                pooled,
                state: Mutex::new(State {
                    phase: Phase::PendingAttach,
                    generation: 0,
                    settlement: None,
                    slot,
                    abort: None,
                    outcome: None,
                    waiter: None,
                }),
                cancel: Arc::default(),
                #[cfg(feature = "internal-probes")]
                peer,
                #[cfg(feature = "internal-probes")]
                revoke_peer,
                settling,
            }),
            work: Mutex::new(Some(work)),
            maintenance: AtomicBool::default(),
        }
    }
}
#[pymethods]
impl Operation {
    fn start(&self, future: &Bound<'_, PyAny>) -> PyResult<()> {
        let py = future.py();
        self.owner.get().check_owner(
            py,
            #[cfg(feature = "internal-probes")]
            Some(&self.shared.peer),
        )?;
        let work = lock(&self.work).take();
        let mut work = work.ok_or_else(|| invalid(py))?;
        match &mut work {
            #[cfg(feature = "internal-probes")]
            Task::Probe(work, _) => work.check(py)?,
            Task::Session(Job::Reset(_, setup, _)) => setup
                .park_reset(&self.shared.cancel)
                .map_err(|error| errors::initialize(py, error))?,
            Task::Session(_) => {}
        }
        let runtime = async_rt::ensure_runtime(py)?;
        register_active(py, &self.shared)?;
        let waiter = bind_waiter(future, &self.shared)?;
        let weak = Arc::downgrade(&self.shared);
        let mut state = lock(&self.shared.state);
        if state.phase != Phase::PendingAttach {
            drop(state);
            return Err(invalid(py));
        }
        state.phase = Phase::Running;
        state.waiter = Some(waiter);
        let failure = DriverExit {
            shared: self.shared.clone(),
            tracks_ticket: state.slot.is_some() && state.settlement.is_some(),
        };
        let ownership = async_rt::ownership(state.slot.clone());
        drop(state);
        let cancel = self.shared.cancel.clone();
        let notifications = self.owner.get().notifications.clone();
        let success = weak.clone();
        let job = crate::py_util::boxed(py, async move {
            match work {
                #[cfg(feature = "internal-probes")]
                Task::Probe(work, mut output) => {
                    *output = Some(wire::drive(&weak, *work).await);
                    Outcome::Probe(output)
                }
                Task::Session(job) => Outcome::Session(job.drive(&cancel).await),
            }
        })
        .inspect_err(|_| self.shared.revoke())?;
        let job = Box::into_pin(job);
        #[cfg(test)]
        async_rt::fault_tests::record_job_layout(&job);
        let handle = runtime
            .spawn(
                ownership,
                job,
                move |outcome| {
                    if let Some(shared) = success.upgrade() {
                        #[cfg(test)]
                        if matches!(&outcome, Outcome::Session(Delivery::Alive(_))) {
                            async_rt::fault_tests::complete_ping();
                        }
                        shared.complete(outcome);
                    }
                    Publication(success, notifications)
                },
                move || failure.shared.clone().fault(),
            )
            .inspect_err(|_| self.shared.revoke())?;
        let mut state = lock(&self.shared.state);
        if state.phase == Phase::Running {
            state.abort = Some(handle);
        } else if state.phase == Phase::Revoked {
            drop(state);
            handle.abort();
        }
        Ok(())
    }
    fn cancelled(&self) {
        if self.owner.get().pid == id()
            && let Some(registration) = self.shared.pooled.as_ref().and_then(Weak::upgrade)
        {
            registration.discard_closed(true);
        }
    }
    fn settling(&self) -> bool {
        self.shared.settling.load(SeqCst)
    }
    fn cancel_waiter(&self) {
        self.release(Release::WaiterCancelled);
    }
    fn cancel(&self) {
        self.release(Release::Revoke);
    }
    fn deliver(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.owner.get().check_owner(
            py,
            #[cfg(feature = "internal-probes")]
            Some(&self.shared.peer),
        )?;
        let (outcome, waiter) = {
            let mut state = lock(&self.shared.state);
            if state.phase != Phase::Notified {
                drop(state);
                return Err(invalid(py));
            }
            state.phase = Phase::Delivered;
            (state.outcome.take(), state.waiter.take())
        };
        drop(waiter);
        match outcome.ok_or_else(|| invalid(py))? {
            Outcome::Fault => Err(async_rt::internal(py)),
            Outcome::Session(result) => {
                let maintenance = self.maintenance.load(SeqCst) && result.remote_failure();
                match result.deliver(py, self.owner.clone_ref(py)) {
                    Err(error) if maintenance && crate::pool::remote_failure(py, &error) => Ok(
                        crate::py_util::py_new(py, RemoteFailure(error.into_value(py).into_any()))?
                            .into_any(),
                    ),
                    result => result,
                }
            }
            #[cfg(feature = "internal-probes")]
            Outcome::Probe(mut result) => {
                let (count, pending) = result
                    .take()
                    .ok_or_else(|| invalid(py))?
                    .map_err(|error| error.python(py))?;
                if let Some(stream) = pending {
                    self.shared
                        .peer
                        .install(stream)
                        .map_err(|error| error.python(py))?;
                }
                Ok(crate::py_util::int_usize(py, count)?.into_any().unbind())
            }
        }
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.owner)?;
        visit.call(lock(&self.shared.state).waiter.as_deref())
    }
    fn __clear__(&self) {
        self.cancel();
    }
}

#[cfg(feature = "internal-probes")]
#[pyclass(frozen, module = "sqlaero._sqlaero", name = "_AsyncPeer")]
struct Client {
    owner: Py<BoundLoop>,
    #[cfg(feature = "internal-probes")]
    peer: Arc<Peer>,
    reader: Py<Reader>,
    ticket: Mutex<Option<OwnedOperation>>,
}
#[cfg(feature = "internal-probes")]
#[pymethods]
impl Client {
    #[new]
    fn new(py: Python<'_>, types: Py<crate::input::ScalarTypes>) -> PyResult<Self> {
        let owner = crate::py_util::py_new(py, BoundLoop::new(py)?)?;
        let peer = Arc::new(Peer::default());
        async_rt::register_transport(
            py,
            Arc::downgrade(&peer) as Weak<dyn async_rt::ForkTransport>,
        )?;
        Ok(Self {
            owner,
            peer,
            reader: crate::py_util::py_new(
                py,
                Reader::empty(types.get().output_types().clone_ref(py)),
            )?,
            ticket: Mutex::default(),
        })
    }
    fn connect(
        &self,
        py: Python<'_>,
        port: u16,
        tls: bool,
        timeout_ms: u64,
    ) -> PyResult<Operation> {
        self.check(py)?;
        Operation::new(
            py,
            self.owner.clone_ref(py),
            self.peer.clone(),
            Work::connect(port, tls, Duration::from_millis(timeout_ms)),
            true,
        )
    }
    fn check(&self, py: Python<'_>) -> PyResult<()> {
        self.owner.get().check_owner(py, Some(&self.peer))
    }
    fn begin(&self, py: Python<'_>) -> PyResult<()> {
        self.check(py)?;
        let ticket = Reader::owned_operation(self.reader.clone_ref(py), py)?;
        let old = lock(&self.ticket).replace(ticket);
        drop(old);
        self.peer.reset_prefix();
        Ok(())
    }
    fn end(&self) {
        let old = lock(&self.ticket).take();
        drop(old);
    }
    #[pyo3(signature=(packet,stream=false,cut=0))]
    fn request(
        &self,
        py: Python<'_>,
        mut packet: Option<PyRefMut<'_, Packet>>,
        stream: bool,
        cut: usize,
    ) -> PyResult<Operation> {
        self.check(py)?;
        let work = if let Some(packet) = packet.as_mut() {
            Work::request(
                packet.request.take().ok_or_else(|| invalid(py))?,
                packet.budget.take().ok_or_else(|| invalid(py))?,
                stream,
                cut,
            )
        } else {
            Work::resume(cut)
        };
        Operation::new(py, self.owner.clone_ref(py), self.peer.clone(), work, false)
    }
    fn slow(&self, py: Python<'_>, milliseconds: u16) -> PyResult<Operation> {
        self.check(py)?;
        Operation::new(
            py,
            self.owner.clone_ref(py),
            self.peer.clone(),
            Work::slow(milliseconds),
            false,
        )
    }
    fn queue_slot(&self, py: Python<'_>) -> PyResult<()> {
        self.check(py)?;
        self.peer.queue_slot();
        Ok(())
    }
    fn pool_state(&self, py: Python<'_>) -> PyResult<(usize, usize)> {
        self.check(py)?;
        Ok(self.peer.pool_state())
    }
    fn state(&self, py: Python<'_>) -> PyResult<wire::Snapshot> {
        self.check(py)?;
        Ok(self.peer.snapshot())
    }
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        self.check(py)?;
        self.peer.close();
        Ok(())
    }
    fn release_cut(&self) {
        self.peer.release_cut();
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.owner)?;
        visit.call(&self.reader)?;
        if lock(&self.ticket).is_some() {
            visit.call(&self.reader)?;
        }
        Ok(())
    }
    fn __clear__(&self) {
        self.end();
        self.peer.close();
    }
}

pub(crate) fn cancelled(value: &Bound<'_, PyAny>) -> bool {
    CANCELLED
        .get()
        .is_some_and(|ty| crate::py_util::matches_exception(value, ty.bind(value.py())))
}
static CANCELLED: OnceLock<Py<pyo3::types::PyType>> = OnceLock::new();
pub(crate) fn prepare_driver(py: Python<'_>) -> PyResult<()> {
    once_try_init(&CANCELLED, || {
        Ok(py
            .import(PyString::from_bytes(py, b"asyncio")?)?
            .getattr(PyString::from_bytes(py, b"CancelledError")?)?
            .cast_into::<pyo3::types::PyType>()?
            .unbind())
    })?;
    Ok(())
}

// Keep the completion bit native. Returning the object directly avoids a
// fallible tuple allocation after an operation or lease has changed hands.
pub(crate) type Step = PyResult<(bool, Py<PyAny>)>;

// Each literal owns one immutable name. Keep attribute resolution dynamic.
macro_rules! fixed_name {
    ($py:expr, $name:literal) => {{
        static NAME: std::sync::OnceLock<Py<PyString>> = std::sync::OnceLock::new();
        let py = $py;
        crate::py_util::once_try_init(&NAME, || PyString::from_bytes(py, $name).map(Bound::unbind))?
            .bind(py)
    }};
}
pub(crate) use fixed_name;

/// Resolve a hook on each call so injection and module replacement stay visible.
pub(crate) fn hook<'py>(py: Python<'py>, name: &[u8]) -> PyResult<Bound<'py, PyAny>> {
    let bridge = module(py)?;
    let key = match name {
        b"_local" => fixed_name!(py, b"_local"),
        b"_drive" => fixed_name!(py, b"_drive"),
        b"_group" => fixed_name!(py, b"_group"),
        b"_run" => fixed_name!(py, b"_run"),
        b"_attempts" => fixed_name!(py, b"_attempts"),
        _ => return bridge.getattr(PyString::from_bytes(py, name)?),
    };
    bridge.getattr(key)
}
pub(crate) fn wait(work: Bound<'_, PyAny>) -> Step {
    Ok((false, work.unbind()))
}

// Only the loop owns the continuation. Drop all references on completion,
// including when a traceback keeps the Python driver frame alive.
macro_rules! stepper {
    ($class:ident, $state:ident, $($field:ident),+) => {
        crate::async_bridge::stepper!(@state $class, $state, $($field),+);

        impl $state {
            fn drive(self, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
                crate::async_bridge::prepare_driver(py)?;
                crate::async_bridge::hook(py, b"_drive")?.call1((self.into_step(py)?,))
            }
        }
    };
    (@state $class:ident, $state:ident, $($field:ident),+) => {
        #[pyclass(module = "sqlaero._sqlaero")]
        struct $class(Option<$state>);

        impl $state {
            fn into_step(self, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
                crate::py_util::bound_new(py, $class(Some(self))).map(Bound::into_any)
            }
        }

        #[pymethods]
        impl $class {
            fn step(
                &mut self,
                py: Python<'_>,
                reply: &Bound<'_, PyAny>,
                error: &Bound<'_, PyAny>,
            ) -> PyResult<Py<PyAny>> {
                let state = self.0.as_mut().ok_or_else(|| {
                    crate::errors::internal_state(py, "Inactive async driver")
                })?;
                let error = (!error.is_none()).then(|| PyErr::from_value(error.clone()));
                let result = state.advance(py, reply, error);
                if !matches!(result, Ok((false, _))) {
                    self.0 = None;
                }
                result.map(|(_, value)| value)
            }

            #[getter]
            fn done(&self) -> bool {
                self.0.is_none()
            }

            fn __traverse__(
                &self,
                visit: pyo3::class::PyVisit<'_>,
            ) -> Result<(), pyo3::class::PyTraverseError> {
                if let Some(state) = &self.0 {
                    $(visit.call(&state.$field)?;)+
                }
                Ok(())
            }

            fn __clear__(&mut self) {
                self.0 = None;
            }
        }
    }
}
pub(crate) use stepper;

#[cfg(feature = "internal-probes")]
#[cfg(test)]
#[pyfunction]
pub(crate) fn batch_probe(py: Python<'_>, overflow: bool) -> PyResult<Operation> {
    let owner = BoundLoop::pool(py)?;
    if overflow && let Some(queue) = &owner.notifications {
        lock(&queue.pending).resize_with(32, Weak::new);
    }
    Operation::new(
        py,
        crate::py_util::py_new(py, owner)?,
        Arc::default(),
        Work::slow(0),
        false,
    )
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.setattr(
        pyo3::types::PyString::from_bytes(module.py(), b"_cursor_local")?,
        wrap_pyfunction!(crate::async_cursor::_cursor_local, module)?,
    )?;
    module.setattr(
        pyo3::types::PyString::from_bytes(module.py(), b"_async_arrow_counts")?,
        wrap_pyfunction!(crate::input::arrow::_async_arrow_counts, module)?,
    )?;
    crate::register_private::<BoundLoop>(module)?;
    crate::register_private::<Acquire>(module)?;
    #[cfg(feature = "internal-probes")]
    crate::register_private::<Client>(module)?;
    crate::register_private::<Operation>(module)?;
    crate::register_private::<crate::async_pool::QueueWait>(module)?;
    #[cfg(feature = "internal-probes")]
    Planner::register_batch(module)?;
    Ok(())
}

#[cfg(feature = "internal-probes")]
#[cfg(test)]
#[test]
fn bridge_handoff_sizes() {
    eprintln!(
        "Outcome {} Probe {}",
        size_of::<Outcome>(),
        size_of::<wire::Outcome>()
    );
}

#[cfg(test)]
#[test]
fn cold_notification_types_report_memory_error() -> PyResult<()> {
    crate::in_fresh_process(
        ["Drain", "Confirm", "Posted", "RetryWake", "Operation"],
        |name| {
            Python::initialize();
            Python::attach(|py| {
                let probe = crate::providers::AllocationProbe::new(py)?;
                let module = PyModule::new(py, "loop")?;
                let queue = Arc::new(Notifications {
                    pid: id(),
                    event_loop: PyWeakrefReference::new(&module)?.unbind(),
                    pending: Mutex::default(),
                });
                let initialize = || -> PyResult<()> {
                    match name {
                        "Drain" => {
                            let drain = Drain {
                                queue: queue.clone(),
                                consumed: AtomicBool::new(true),
                            };
                            crate::py_util::py_new(py, drain)?;
                        }
                        "Confirm" => {
                            crate::py_util::py_new(py, Confirm(Weak::<Shared>::new()))?;
                        }
                        "Posted" => {
                            crate::class_type::<Posted>(py)?;
                        }
                        "RetryWake" => {
                            crate::class_type::<RetryWake>(py)?;
                        }
                        _ => {
                            crate::class_type::<Operation>(py)?;
                        }
                    }
                    Ok(())
                };
                let (result, ignored) = probe.run(0, initialize)?;
                assert!(!ignored);
                assert!(
                    result
                        .unwrap_err()
                        .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
                );
                initialize()?;
                Ok(())
            })
        },
    )
}

#[cfg(test)]
#[test]
fn pool_connection_cycles_without_weakrefs() -> PyResult<()> {
    // Use real loopback traffic, then bind the delivered connection to a
    // non-weakrefable loop for collection without driving any more I/O.
    #[pyfunction]
    fn bind_loop(py: Python<'_>, owner: &BoundLoop) -> PyResult<()> {
        let replacement = BoundLoop::new(py)?
            .reference
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(matches!(replacement, Some(Reference::Strong(_))));
        let old = std::mem::replace(&mut *lock(&owner.reference), replacement);
        drop(old);
        Ok(())
    }
    crate::in_fresh_process(["idle", "request", "cleanup"], |case| {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let globals = crate::py_util::dict_new(py)?;
            globals.set_item("native", module)?;
            globals.set_item("case", case)?;
            globals.set_item("bind_loop", wrap_pyfunction!(bind_loop, py)?)?;
            globals.set_item(
                "root",
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
            )?;
            py.run(
                c"
import asyncio, gc, sys
sys.modules['sqlaero._sqlaero'] = native
sys.path[:0] = [str(root), str(root / 'python')]
import sqlaero as s
from tests._support.loopback import capture
from tests._support.commands import begin, silence
collected = []
class Loop:
    __slots__ = ('link',)
    def __del__(self):
        collected.append(case)

def server(peer):
    if case == 'cleanup':
        begin(peer)
    silence(peer)

async def cycle():
    pool = s.AsyncPool(settings, max_size=1)
    connection = await pool.acquire()
    if case == 'cleanup':
        await connection.begin()
        target = connection._pool_return(False)
    else:
        await connection.close()
        assert pool.stats().idle == 1
        target = pool if case == 'idle' else pool._start(False)
    assert gc.is_tracked(target)
    held = next(x for x in gc.get_referents(target) if isinstance(x, native.AsyncConnection))
    owner = next(x for x in gc.get_referents(held) if isinstance(x, native._BoundLoop))
    proxy = Loop()
    proxy.link = target
    original = asyncio.get_running_loop()
    try:
        asyncio.events._set_running_loop(proxy)
        bind_loop(owner)
    finally:
        asyncio.events._set_running_loop(original)

async def verify():
    await cycle()
    await asyncio.sleep(0)
    gc.collect()
    gc.collect()
    assert collected == [case], collected

with capture(server) as settings:
    asyncio.run(asyncio.wait_for(verify(), 5))
",
                Some(&globals),
                None,
            )
        })
    })
}

struct Acquisition {
    owner: Py<Acquire>,
    enter: bool,
    exit: Option<Py<PyAny>>,
    closing: Option<Py<crate::async_connection::AsyncConnection>>,
}
stepper!(AcquireStep, Acquisition, owner, exit, closing);
impl Acquisition {
    fn failed_exit(&self, py: Python<'_>, error: PyErr) -> Step {
        if let Some(conn) = &self.closing {
            conn.get().abandon(cancelled(error.value(py).as_any()));
            if let Some(value) = &self.exit
                && !value.is_none(py)
                && error.is_instance_of::<pyo3::exceptions::PyException>(py)
            {
                errors::additional(
                    py,
                    &PyErr::from_value(value.bind(py).clone()),
                    error,
                    "connection.close",
                );
                return Ok((true, py.None()));
            }
        }
        Err(error)
    }
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        if let Some(error) = error {
            return self.failed_exit(py, error);
        }
        if self.closing.is_some() {
            return Ok((true, py.None()));
        }
        if std::mem::take(&mut self.enter) {
            let factory = self.owner.get().consume(py)?;
            return wait(acquire(factory.bind(py))?);
        }
        if let Some(value) = &self.exit {
            let resource = self.owner.get().release(py)?;
            if let Ok(connection) =
                resource.cast_bound::<crate::async_connection::AsyncConnection>(py)
            {
                self.closing = Some(connection.clone().unbind());
                let primary = (!value.is_none(py)).then_some(value);
                let work = crate::async_connection::pooled_close(connection, primary, true)
                    .and_then(|work| match work {
                        Some(work) => Ok(work),
                        None => crate::async_connection::exit(connection, value.bind(py)),
                    });
                return match work {
                    Ok(work) => wait(work),
                    Err(error) => self.failed_exit(py, error),
                };
            }
            #[cfg(feature = "internal-probes")]
            resource.cast_bound::<Client>(py)?.get().close(py)?;
            return Ok((true, py.None()));
        }
        if !reply.is_none() {
            self.owner.get().claim(reply.clone().unbind());
        }
        Ok((true, reply.clone().unbind()))
    }
}

fn acquire<'py>(factory: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if let Ok(pool) = factory.cast::<crate::async_pool::AsyncPool>() {
        crate::async_pool::borrow(pool)
    } else {
        factory.call0()
    }
}
