#![deny(unsafe_code)]
//! Loop-owned inputs and delivery. Only native requests enter the reactor.
mod wire;

use crate::async_connection::{Delivery, Job};
use crate::{
    async_rt, errors,
    providers::{ImportKeys, loaded_module, module_dict, provider_key},
    py_util::once_try_init,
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
use sqlaero_core::{
    error::ClientErrorCode,
    session::shared::SharedOperationSlot,
    transport::{
        asynchronous::CancelGate,
        deadline::{IoBudget, TimeoutKind},
    },
};
use std::{
    process::id,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};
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
    py.import(NAME)
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}
fn invalid() -> PyErr {
    PyRuntimeError::new_err("inactive asynchronous operation")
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
        Ok(py.import("_asyncio")?.getattr("get_running_loop")?.unbind())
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

#[pyclass(frozen, name = "_BoundLoop", module = "sqlaero._sqlaero")]
pub(crate) struct BoundLoop {
    pid: u32,
    reference: Mutex<Option<Reference>>,
    pub(crate) notifications: Option<Arc<Notifications>>,
    pub(crate) pooled: Option<Weak<crate::async_connection::Registration>>,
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

    fn check_owner(&self, py: Python<'_>, peer: Option<&Peer>) -> PyResult<()> {
        if self.pid != id() {
            if let Some(peer) = peer {
                peer.close();
            }
            return Err(wrong_loop(py));
        }
        let current = running(py)?;
        let matches = match &*lock(&self.reference) {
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
        self.check_owner(py, None)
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
        lock(&self.factory).take().ok_or_else(invalid)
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
        self.consume(py)?
            .bind(py)
            .call0()?
            .call_method0("__await__")
    }
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let factory = slf.get().consume(py)?;
        module(py)?.call_method1("_enter", (slf, factory))
    }
    fn claim(&self, resource: Py<PyAny>) {
        *lock(&self.resource) = Some(resource);
    }
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        _ty: &Bound<'py, PyAny>,
        _value: &Bound<'py, PyAny>,
        _tb: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        module(slf.py())?.call_method1("_release", (slf, _ty, _value, _tb))
    }
    fn release(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let resource = lock(&self.resource)
            .as_ref()
            .map(|peer| peer.clone_ref(py))
            .ok_or_else(invalid)?;
        if let Ok(peer) = resource.cast_bound::<Client>(py) {
            peer.get().check(py)?;
        } else {
            resource
                .cast_bound::<crate::async_connection::AsyncConnection>(py)?
                .get()
                .check(py)?;
        }
        let claimed = lock(&self.resource)
            .take_if(|peer| peer.is(&resource))
            .ok_or_else(invalid)?;
        Ok(claimed)
    }
    fn __repr__(&self) -> &'static str {
        "_AsyncAcquire(...)"
    }
    fn __reduce__(&self) -> PyResult<()> {
        Err(PyTypeError::new_err(
            "cannot pickle an asynchronous acquisition",
        ))
    }
    fn __reduce_ex__(&self, _protocol: i32) -> PyResult<()> {
        self.__reduce__()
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

#[pyclass(module = "sqlaero._sqlaero")]
pub(crate) struct Packet {
    request: Option<Request>,
    budget: Option<IoBudget>,
}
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
    Probe(Box<Work>),
    Session(Job),
}
enum Outcome {
    Fault,
    Probe(Box<wire::Outcome>),
    Session(Box<Delivery>),
}
struct State {
    phase: Phase,
    slot: Option<Arc<SharedOperationSlot>>,
    abort: Option<tokio::task::AbortHandle>,
    outcome: Option<Outcome>,
    waiter: Option<Waiter>,
}

pub(crate) type Waiter = Arc<Py<PyWeakrefReference>>;

pub(crate) trait Wake: Send + Sync + 'static {
    fn pid(&self) -> u32;
    fn pending(&self) -> Option<Waiter>;
    fn confirm(&self) -> bool;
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
        if !running(py)?.is(waiter.call_method0("get_loop")?) {
            return Err(wrong_loop(py));
        }
        let setter = waiter.get_type().getattr("set_result")?;
        if target.confirm() {
            setter.call1((waiter, value))?;
        }
        Ok(())
    }
}

pub(crate) fn bind_waiter(future: &Bound<'_, PyAny>, target: &Arc<impl Wake>) -> PyResult<Waiter> {
    let weak = Arc::new(PyWeakrefReference::new(future)?.unbind());
    let confirm = Confirm(Arc::downgrade(target) as Weak<dyn Wake>);
    future.setattr("set_result", Py::new(future.py(), confirm)?)?;
    Ok(weak)
}

// asyncio owns the bound method until its Handle runs or is discarded.
// Keep the weakref on the receiver, never an extra strong edge to the Handle.
#[pyclass(frozen)]
struct Posted(Weak<dyn Wake>);

#[pymethods]
impl Posted {
    fn __call__(&self, py: Python<'_>, _reference: &Bound<'_, PyAny>) {
        let Some(target) = self.0.upgrade() else {
            return;
        };
        if target.pid() != id() {
            return;
        }
        let Some(receiver) = target.pending() else {
            return;
        };
        // A custom _wake may defer set_result on a live loop. Only loop
        // closure invalidates all queued copies of the callback at once.
        let closed = receiver.bind(py).upgrade().is_none_or(|waiter| {
            waiter
                .call_method0("get_loop")
                .and_then(|owner| owner.call_method0("is_closed"))
                .and_then(|closed| closed.is_truthy())
                .unwrap_or(true)
        });
        if closed {
            target.abandon()
        }
    }
}

// None is terminal (lost receiver, closed loop or shutdown). Only a rejected
// post to a live receiver warrants another attempt.
fn post(target: &Arc<impl Wake>, retry: bool) -> Option<bool> {
    if target.pid() != id() {
        return None;
    }
    let _guard = async_rt::try_enter_notify()?;
    Python::try_attach(|py| {
        if async_rt::is_exiting() {
            return None;
        }
        let waiter = target.pending()?.bind(py).upgrade()?;
        if retry
            && waiter
                .call_method0("get_loop")
                .ok()?
                .call_method0("is_closed")
                .ok()?
                .is_truthy()
                .ok()?
        {
            return None;
        }
        let wake = waiter.getattr("_wake").ok()?;
        let post = waiter.getattr("_post").ok()?;
        target.pending()?;
        if async_rt::is_exiting() {
            return None;
        }
        let dropped = Py::new(py, Posted(Arc::downgrade(target) as Weak<dyn Wake>)).ok()?;
        let Ok(handle) = post.call1((&wake,)) else {
            return Some(false);
        };
        // Standard loops return a Handle. Custom posts may only retain the
        // callback and return None. Keep both alive through registration.
        let watch = PyWeakrefReference::new_with(&handle, &dropped)
            .or_else(|_| PyWeakrefReference::new_with(&wake, dropped))
            .ok()?;
        waiter.setattr("_posted_wake", watch).ok()?;
        Some(true)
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
        if waiter.call_method0("_wake_local").is_ok() {
            return true;
        }
    } else {
        match post(target, false) {
            Some(true) => return true,
            None => return false,
            Some(false) => {}
        }
    }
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
                for _ in 0..3 {
                    let Some(target) = weak.upgrade() else { return };
                    match post(&target, true) {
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
    pooled: Option<Weak<crate::async_connection::Registration>>,
    state: Mutex<State>,
    cancel: Arc<CancelGate>,
    peer: Arc<Peer>,
    revoke_peer: bool,
    settling: Arc<AtomicBool>,
}

static ACTIVE: Mutex<Vec<Weak<dyn Wake>>> = Mutex::new(Vec::new());

pub(crate) fn register_active(py: Python<'_>, target: &Arc<impl Wake>) -> PyResult<()> {
    static HOOK: OnceLock<()> = OnceLock::new();
    once_try_init(&HOOK, || async_rt::register_exit_hook(py, revoke_all))?;
    let mut active = lock(&ACTIVE);
    if async_rt::is_exiting() {
        drop(active);
        return Err(invalid());
    }
    if active.len() == active.capacity() {
        active.retain(|entry| entry.strong_count() > 0);
    }
    if active.try_reserve(1).is_err() {
        drop(active);
        return Err(errors::memory_error(py));
    }
    active.push(Arc::downgrade(target) as Weak<dyn Wake>);
    Ok(())
}

fn revoke_all() {
    let active = std::mem::take(&mut *lock(&ACTIVE));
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
            let drain = match Py::new(
                py,
                Drain {
                    queue: self.clone(),
                    consumed: AtomicBool::new(true),
                },
            ) {
                Ok(drain) => drain,
                Err(error) => {
                    handled = true;
                    self.recover(&owner, error);
                    return;
                }
            };
            handled = true;
            drain.get().consumed.store(false, SeqCst);
            if let Err(error) = owner.call_method1("call_soon_threadsafe", (&drain,)) {
                if drain.get().consumed.swap(true, SeqCst) {
                    error.write_unraisable(py, Some(&owner));
                } else {
                    self.recover(&owner, error);
                }
            }
        });
        if !handled {
            self.discard();
        }
        true
    }

    fn recover(&self, owner: &Bound<'_, PyAny>, error: PyErr) {
        let entries = std::mem::take(&mut *lock(&self.pending));
        let py = owner.py();
        // A live custom loop can reject this post transiently. Retry only
        // the notification through each waiter's original bound method.
        let open = matches!(
            owner
                .call_method0("is_closed")
                .and_then(|value| value.is_truthy()),
            Ok(false)
        );
        if open {
            error.write_unraisable(py, Some(owner));
        }
        for entry in entries {
            if let Some(shared) = entry.upgrade() {
                if open && !async_rt::is_exiting() {
                    shared.post();
                } else {
                    shared.abandon();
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
            return Err(invalid());
        }
        // A custom loop may queue this callback before reporting a failure.
        if self.consumed.swap(true, SeqCst) {
            return Ok(());
        }
        let entries = std::mem::take(&mut *lock(&self.queue.pending));
        let current = running(py);
        let valid = current.as_ref().is_ok_and(|event_loop| {
            self.queue
                .event_loop
                .bind(py)
                .upgrade()
                .is_some_and(|owner| event_loop.is(owner))
        });
        for entry in entries {
            let Some(shared) = entry.upgrade() else {
                continue;
            };
            if valid
                && let Some(future) = shared.pending().and_then(|weak| weak.bind(py).upgrade())
                && !shared.cancel.cancelled()
            {
                match future.call_method0("_wake") {
                    Ok(_) => continue,
                    Err(error) => error.write_unraisable(py, Some(&future)),
                }
            }
            shared.abandon();
        }
        if valid { Ok(()) } else { Err(wrong_loop(py)) }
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

impl Shared {
    fn revoke(&self) {
        self.release(false);
    }
    fn release(&self, unconfirmed_only: bool) {
        let mut state = lock(&self.state);
        if unconfirmed_only && state.phase != Phase::Confirmed {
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
        if matches!(state.phase, Phase::Delivered | Phase::Revoked) {
            return;
        }
        state.phase = Phase::Revoked;
        let abort = state.abort.take();
        let waiter = state.waiter.take();
        let outcome = state.outcome.take();
        drop(state);
        self.cancel.cancel();
        // A confirmed reply can restore its lease, then retire the wire by
        // dropping the last unread response owner. Settle after both drops.
        let unclaimed = outcome.is_some();
        drop((waiter, outcome));
        if unclaimed && let Some(registration) = self.pooled.as_ref().and_then(Weak::upgrade) {
            registration.discard_closed(true);
        }
        if let Some(abort) = abort {
            abort.abort();
        }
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
    fn confirm(&self) -> bool {
        let mut state = lock(&self.state);
        if state.phase != Phase::Confirmed {
            return false;
        }
        state.phase = Phase::Notified;
        true
    }
    fn abandon(&self) {
        self.release(true)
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
        self.peer.close();
        if let Some(registration) = self.pooled.as_ref().and_then(Weak::upgrade) {
            registration.discard_closed(false);
        }
        drop(old);
        self.complete(Outcome::Fault);
        self.notify(None);
    }
}

#[pyclass(frozen, name = "_AsyncOperation", module = "sqlaero._sqlaero")]
pub(crate) struct Operation {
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
    pub(crate) fn slot(&self) -> Option<Arc<SharedOperationSlot>> {
        lock(&self.shared.state).slot.clone()
    }
    fn new(owner: Py<BoundLoop>, peer: Arc<Peer>, work: Work, revoke_peer: bool) -> Self {
        Self::build(
            owner,
            peer,
            Task::Probe(Box::new(work)),
            revoke_peer,
            None,
            Arc::default(),
        )
    }
    pub(crate) fn session(
        owner: Py<BoundLoop>,
        job: Job,
        slot: Option<Arc<SharedOperationSlot>>,
        settling: Arc<AtomicBool>,
    ) -> Self {
        Self::build(
            owner,
            Arc::default(),
            Task::Session(job),
            false,
            slot,
            settling,
        )
    }
    fn build(
        owner: Py<BoundLoop>,
        peer: Arc<Peer>,
        work: Task,
        revoke_peer: bool,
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
                    slot,
                    abort: None,
                    outcome: None,
                    waiter: None,
                }),
                cancel: Arc::default(),
                peer,
                revoke_peer,
                settling,
            }),
            work: Mutex::new(Some(work)),
        }
    }
}
#[pymethods]
impl Operation {
    fn start(&self, future: &Bound<'_, PyAny>) -> PyResult<()> {
        let py = future.py();
        self.owner.get().check_owner(py, Some(&self.shared.peer))?;
        let work = lock(&self.work).take();
        let mut work = work.ok_or_else(invalid)?;
        match &mut work {
            Task::Probe(work) => work.check(py)?,
            Task::Session(Job::Reset(_, setup)) => setup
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
            return Err(invalid());
        }
        state.phase = Phase::Running;
        state.waiter = Some(waiter);
        let ownership = async_rt::ownership(state.slot.clone());
        drop(state);
        let cancel = self.shared.cancel.clone();
        let notifications = self.owner.get().notifications.clone();
        let failure = self.shared.clone();
        let success = weak.clone();
        let handle = runtime
            .spawn(
                ownership,
                async move {
                    match work {
                        Task::Probe(work) => {
                            Outcome::Probe(Box::new(wire::drive(&weak, *work).await))
                        }
                        Task::Session(job) => Outcome::Session(Box::new(job.drive(&cancel).await)),
                    }
                },
                move |outcome| {
                    if let Some(shared) = success.upgrade() {
                        #[cfg(test)]
                        if matches!(&outcome, Outcome::Session(result) if matches!(**result, Delivery::Alive(_))) {
                            async_rt::fault_tests::complete_ping();
                        }
                        shared.complete(outcome);
                    }
                    Publication(success, notifications)
                },
                move || failure.fault(),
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
    fn cancel(&self) {
        self.shared.revoke();
        drop(lock(&self.work).take());
    }
    fn deliver(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.owner.get().check_owner(py, Some(&self.shared.peer))?;
        let (outcome, waiter) = {
            let mut state = lock(&self.shared.state);
            if state.phase != Phase::Notified {
                drop(state);
                return Err(invalid());
            }
            state.phase = Phase::Delivered;
            (state.outcome.take(), state.waiter.take())
        };
        drop(waiter);
        let (count, pending) = match outcome.ok_or_else(invalid)? {
            Outcome::Fault => return Err(async_rt::internal(py)),
            Outcome::Session(result) => return result.deliver(py, self.owner.clone_ref(py)),
            Outcome::Probe(result) => *result,
        }
        .map_err(|error| error.python(py))?;
        if let Some(stream) = pending {
            self.shared
                .peer
                .install(stream)
                .map_err(|error| error.python(py))?;
        }
        Ok(crate::py_util::int_usize(py, count)?.into_any().unbind())
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.owner)?;
        visit.call(lock(&self.shared.state).waiter.as_deref())
    }
    fn __clear__(&self) {
        self.cancel();
    }
}

#[pyclass(frozen, module = "sqlaero._sqlaero", name = "_AsyncPeer")]
struct Client {
    owner: Py<BoundLoop>,
    peer: Arc<Peer>,
    reader: Py<Reader>,
    ticket: Mutex<Option<OwnedOperation>>,
}
#[pymethods]
impl Client {
    #[new]
    fn new(py: Python<'_>, types: Py<crate::input::ScalarTypes>) -> PyResult<Self> {
        let owner = Py::new(py, BoundLoop::new(py)?)?;
        let peer = Arc::new(Peer::default());
        async_rt::register_transport(
            py,
            Arc::downgrade(&peer) as Weak<dyn async_rt::ForkTransport>,
        )?;
        Ok(Self {
            owner,
            peer,
            reader: Py::new(py, Reader::empty(types.get().output_types().clone_ref(py)))?,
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
        Ok(Operation::new(
            self.owner.clone_ref(py),
            self.peer.clone(),
            Work::connect(port, tls, Duration::from_millis(timeout_ms)),
            true,
        ))
    }
    fn check(&self, py: Python<'_>) -> PyResult<()> {
        self.owner.get().check_owner(py, Some(&self.peer))
    }
    fn begin(&self, py: Python<'_>) -> PyResult<()> {
        self.check(py)?;
        let ticket = Reader::owned_operation(self.reader.clone_ref(py), py)?;
        *lock(&self.ticket) = Some(ticket);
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
                packet.request.take().ok_or_else(invalid)?,
                packet.budget.take().ok_or_else(invalid)?,
                stream,
                cut,
            )
        } else {
            Work::resume(cut)
        };
        Ok(Operation::new(
            self.owner.clone_ref(py),
            self.peer.clone(),
            work,
            false,
        ))
    }
    fn slow(&self, py: Python<'_>, milliseconds: u16) -> PyResult<Operation> {
        self.check(py)?;
        Ok(Operation::new(
            self.owner.clone_ref(py),
            self.peer.clone(),
            Work::slow(milliseconds),
            false,
        ))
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

#[pyfunction]
fn _async_cancelled_error(py: Python<'_>) -> PyResult<Py<PyAny>> {
    static CANCELLED: OnceLock<Py<PyAny>> = OnceLock::new();
    Ok(once_try_init(&CANCELLED, || {
        Ok(py.import("asyncio")?.getattr("CancelledError")?.unbind())
    })?
    .clone_ref(py))
}

#[cfg(test)]
#[pyfunction]
pub(crate) fn batch_probe(py: Python<'_>, overflow: bool) -> PyResult<Operation> {
    let owner = BoundLoop::pool(py)?;
    if overflow && let Some(queue) = &owner.notifications {
        lock(&queue.pending).resize_with(32, Weak::new);
    }
    Ok(Operation::new(
        Py::new(py, owner)?,
        Arc::default(),
        Work::slow(0),
        false,
    ))
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.setattr(
        "_async_cancelled_error",
        wrap_pyfunction!(_async_cancelled_error, module)?,
    )?;
    module.setattr(
        "_async_arrow_counts",
        wrap_pyfunction!(crate::input::arrow::_async_arrow_counts, module)?,
    )?;
    module.setattr("_BoundLoop", crate::class_type::<BoundLoop>(py)?)?;
    module.setattr("_AsyncAcquire", crate::class_type::<Acquire>(py)?)?;
    module.setattr("_AsyncPeer", crate::class_type::<Client>(py)?)?;
    module.setattr("_AsyncOperation", crate::class_type::<Operation>(py)?)?;
    module.setattr(
        "_PoolWait",
        crate::class_type::<crate::async_pool::QueueWait>(py)?,
    )?;
    Planner::register_batch(module)
}
