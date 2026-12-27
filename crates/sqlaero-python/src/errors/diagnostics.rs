//! Immutable error snapshots at the Python boundary, without retaining frames.
//!
//! Python GC owns graph edges so genuine shared/cyclic exception chains remain
//! readable and collectible. The short-lived capture map only preserves object
//! identity during capture; it is not a persistent registry or public node ID.

use super::{SQLAeroError, attribute, memory_error, message};
use crate::py_util::{self, tuple_from_ready_vec};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyBaseException, PyRuntimeError, PyTypeError};
use pyo3::types::{PyBool, PyBoolMethods, PyDict, PyInt, PyList, PyString, PyTuple, PyType};
use pyo3::{ffi, prelude::*};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

/// Native facts copied only on a real failure, before its Rust source is dropped.
pub(super) struct Native {
    pub name: Option<&'static str>,
    pub message: String,
    pub os_errno: Option<i32>,
    pub cause: Option<Box<Self>>,
}
#[cfg(test)]
std::thread_local! {
    pub(super) static NATIVE_CAPTURES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Native {
    pub(super) fn capture(
        py: Python<'_>,
        error: &(dyn std::error::Error + 'static),
        name: &'static str,
    ) -> Option<Self> {
        #[cfg(test)]
        NATIVE_CAPTURES.with(|count| count.set(count.get() + 1));
        Self::capture_source(py, error, Some(name), 64).ok()
    }

    fn capture_source(
        py: Python<'_>,
        error: &(dyn std::error::Error + 'static),
        name: Option<&'static str>,
        remaining: usize,
    ) -> PyResult<Self> {
        use sqlaero_core::{
            protocol::framing::WireError,
            transport::{channel::ChannelError, socket::TransportError},
        };
        let io = error.downcast_ref::<std::io::Error>();
        // Transparent native wrappers can delegate Error::source past their
        // immediate stored error. Preserve that actual owned edge explicitly.
        let wrapped: Option<(&dyn std::error::Error, &str)> =
            if let Some(WireError::Io(io) | WireError::Decode(io)) =
                error.downcast_ref::<WireError>()
            {
                Some((io, "std::io::Error"))
            } else if let Some(error) = error.downcast_ref::<ChannelError>() {
                Some(match error {
                    ChannelError::Transport(error) => {
                        (error, "sqlaero_core::transport::socket::TransportError")
                    }
                    ChannelError::Wire(error) => {
                        (error, "sqlaero_core::protocol::framing::WireError")
                    }
                    ChannelError::Tls(error) => (error, "rustls::Error"),
                    ChannelError::Timeout(error) => {
                        (error, "sqlaero_core::transport::deadline::TimeoutKind")
                    }
                })
            } else if let Some(error) = error.downcast_ref::<TransportError>() {
                Some(match error {
                    TransportError::Io(error) => (error, "std::io::Error"),
                    TransportError::Timeout(error) => {
                        (error, "sqlaero_core::transport::deadline::TimeoutKind")
                    }
                })
            } else {
                None
            };
        let source = wrapped
            .map(|(error, name)| (error, Some(name)))
            .or_else(|| error.source().map(|source| (source, None)));
        let cause = match source {
            Some((error, name)) if remaining > 1 => Some(py_util::boxed(
                py,
                Self::capture_source(py, error, name, remaining - 1)?,
            )?),
            Some(_) => {
                return Err(super::builtin_message::<PyRuntimeError>(
                    py,
                    "native diagnostic source chain exceeds its work limit",
                ));
            }
            None => None,
        };
        Ok(Self {
            name: io.map(|_| "std::io::Error").or(name),
            message: message(py, format_args!("{error}"))?,
            os_errno: io.and_then(std::io::Error::raw_os_error),
            cause,
        })
    }

    pub(super) fn try_clone(&self) -> Result<Self, ()> {
        Ok(Self {
            name: self.name,
            message: py_util::try_copy_str(&self.message)?,
            os_errno: self.os_errno,
            cause: self
                .cause
                .as_deref()
                .map(|cause| py_util::try_boxed(cause.try_clone()?))
                .transpose()?,
        })
    }
}

/// An exception's current library diagnostics, separate from returned snapshots.
#[derive(Default)]
pub(super) struct State {
    pub stage: Option<&'static str>,
    pub native: Option<Native>,
    pub additional: Vec<Py<ErrorInfo>>,
    pub cached: Option<Py<ErrorInfo>>,
    pub generation: u64,
}
impl State {
    /// Retire the current representation after recording a real new fact.
    /// The caller must release its guard before dropping the returned reference.
    pub(super) fn invalidate(&mut self) -> Option<Py<ErrorInfo>> {
        self.generation = self.generation.wrapping_add(1);
        self.cached.take()
    }
    pub(super) fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.cached)?;
        for value in &self.additional {
            visit.call(value)?;
        }
        Ok(())
    }
    pub(super) fn clear(&mut self) {
        self.cached = None;
        self.additional.clear();
    }
}

/// An immutable diagnostic snapshot, not an exception or a replayable operation.
///
/// Cause and context preserve their actual independent relationships. Python
/// frames, exception instances and local variables are not kept by this object.
/// Traceback text and the additional-errors tuple are formatted lazily and reused.
#[pyclass(module = "sqlaero.errors", weakref)]
pub(crate) struct ErrorInfo {
    stage: Option<String>,
    exception_type: Option<Py<PyType>>,
    native_type: Option<String>,
    pub(super) message: Py<PyString>,
    native_display: bool,
    code: Option<Py<PyInt>>,
    os_errno: Option<i32>,
    is_server_error: Option<bool>,
    edges: Option<Box<Edges>>,
    suppress_context: bool,
    stack: Option<Py<PyAny>>,
    notes: Py<PyTuple>,
    additional_tuple: OnceLock<Py<PyTuple>>,
    formatted: OnceLock<Option<Py<PyString>>>,
}

// Non-leaves own their edges in the same box that will later link them
// into the drain. No child can be installed without this storage.
#[derive(Default)]
struct Edges {
    cause: Option<Py<ErrorInfo>>,
    context: Option<Py<ErrorInfo>>,
    additional: Vec<Py<ErrorInfo>>,
    next: Option<Box<Edges>>,
}

impl ErrorInfo {
    fn edges_mut(&mut self, py: Python<'_>) -> PyResult<&mut Edges> {
        match &mut self.edges {
            Some(edges) => Ok(edges),
            slot @ None => Ok(slot.insert(py_util::boxed(py, Edges::default())?)),
        }
    }

    fn release_edges(&mut self) {
        // The vector still owns every tuple element during this DECREF.
        self.additional_tuple.take();
        if let Some(edges) = self.edges.take() {
            DRAIN.with(|drain| drain.push(edges));
        }
    }
}

// This const TLS must remain available even inside a later TLS destructor.
// ManuallyDrop prevents registration of a destructor. Only an active guard
// can leave a nonempty head across a DECREF, and it drains on unwind too.
struct Drain {
    active: Cell<bool>,
    head: Cell<ManuallyDrop<Option<Box<Edges>>>>,
}

thread_local! {
    static DRAIN: Drain = const { Drain {
        active: Cell::new(false),
        head: Cell::new(ManuallyDrop::new(None)),
    } };
}

impl Drain {
    fn push(&self, mut edges: Box<Edges>) {
        edges.next = ManuallyDrop::into_inner(self.head.take());
        self.head.set(ManuallyDrop::new(Some(edges)));
        if !self.active.replace(true) {
            let _guard = DrainGuard(self);
            self.empty();
        }
    }

    fn empty(&self) {
        while let Some(mut edges) = ManuallyDrop::into_inner(self.head.take()) {
            // Detach the link before dropping any Py reference. A reentrant
            // destructor only prepends its own box to the remaining list.
            self.head.set(ManuallyDrop::new(edges.next.take()));
            drop(edges);
        }
    }
}

struct DrainGuard<'a>(&'a Drain);

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        self.0.empty();
        self.0.active.set(false);
    }
}

impl Drop for ErrorInfo {
    fn drop(&mut self) {
        self.release_edges();
    }
}

/// Own only this capture's new nodes until all relationship writes finish.
struct Construction<'py> {
    py: Python<'py>,
    nodes: Vec<Py<ErrorInfo>>,
    published: bool,
}
impl<'py> Construction<'py> {
    fn new(py: Python<'py>) -> Self {
        Self {
            py,
            nodes: Vec::new(),
            published: false,
        }
    }
    fn object(&mut self, value: ErrorInfo) -> PyResult<Py<ErrorInfo>> {
        self.nodes
            .try_reserve(1)
            .map_err(|_| super::memory_error(self.py))?;
        let value = Py::new(self.py, value)?;
        // SAFETY: this is a new, attached, privately owned GC object. No
        // callback, allocation, detach, blocking operation or safepoint occurs
        // after construction and before hiding it from GC heap enumeration.
        unsafe { pyo3::ffi::PyObject_GC_UnTrack(value.as_ptr().cast()) };
        // Capacity was reserved before construction; these operations only
        // increment and move an owned reference while the node stays private.
        self.nodes.push(value.clone_ref(self.py));
        Ok(value)
    }
    fn publish(&mut self) {
        for value in &self.nodes {
            // SAFETY: every node belongs to this capture, is still untracked,
            // and all graph fields are now complete and will no longer change.
            unsafe { pyo3::ffi::PyObject_GC_Track(value.as_ptr().cast()) };
        }
        self.published = true;
    }
}
impl Drop for Construction<'_> {
    fn drop(&mut self) {
        if !self.published {
            // Keep all new nodes owned and hidden while breaking partial
            // cycles. Each edge targets another owned new node, so clearing it
            // cannot deallocate that node or run a Python callback here.
            // Previously published additional-error graphs are never modified.
            for value in &self.nodes {
                if let Some(edges) = &mut value.borrow_mut(self.py).edges {
                    edges.cause = None;
                    edges.context = None;
                }
            }
            // PyO3 deallocation accepts untracked objects. Failed partial
            // snapshots never become visible just to make them collectible.
        }
    }
}

pub(super) fn type_dict<'py>(typ: &Bound<'py, PyType>) -> PyResult<Bound<'py, PyDict>> {
    // SAFETY: PyType_GetDict returns a new reference for the live type.
    // Read it without invoking metaclass attribute hooks.
    let dict = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(typ.py(), ffi::PyType_GetDict(typ.as_type_ptr()))?
    };
    Ok(dict.cast_into()?)
}

enum NoteSource<'py> {
    Missing,
    List(Bound<'py, PyList>),
    Unsupported,
}

fn note_source<'py>(value: &Bound<'py, PyAny>) -> PyResult<NoteSource<'py>> {
    let py = value.py();
    let key = PyString::from_bytes(py, b"__notes__")?;
    // A descriptor may override even an instance entry. Never bind it.
    let mut inherited = None;
    for ancestor in value.get_type().mro().iter() {
        if let Some(default) = type_dict(ancestor.cast::<PyType>()?)?.get_item(&key)? {
            if !default.is_exact_instance_of::<PyList>() {
                return Ok(NoteSource::Unsupported);
            }
            inherited = Some(default);
            break;
        }
    }
    // SAFETY: a live BaseException's intrinsic dictionary can be read without
    // invoking its custom __getattribute__ or a user __notes__ descriptor.
    let dictionary = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyObject_GenericGetDict(value.as_ptr(), std::ptr::null_mut()),
        )?
    }
    .cast_into::<PyDict>()
    .map_err(|_| {
        super::builtin_message::<PyTypeError>(py, "exception dictionary must be a dict")
    })?;
    Ok(match dictionary.get_item(key)?.or(inherited) {
        None => NoteSource::Missing,
        Some(notes) => match notes.cast_into::<PyList>() {
            Ok(list) => NoteSource::List(list),
            Err(_) => NoteSource::Unsupported,
        },
    })
}

fn notes<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
    let py = value.py();
    let NoteSource::List(notes) = note_source(value)? else {
        return Ok(PyTuple::empty(py));
    };
    let mut frozen = Vec::new();
    for (index, note) in notes.iter().enumerate() {
        if index % 64 == 0 {
            py.check_signals()?;
        }
        if note.is_instance_of::<PyString>() {
            frozen.try_reserve(1).map_err(|_| memory_error(py))?;
            frozen.push(py_util::unicode_from_object(&note)?.into_any().unbind());
        }
    }
    tuple_from_ready_vec(py, frozen)
}
/// Copy bounded note text for one retained boundary, preferring the latest
/// actual execution facts added by the binding. No live exception is retained.
pub(super) fn retained_notes<'py>(
    value: &Bound<'py, PyAny>,
    remaining: &mut usize,
) -> PyResult<(Option<Bound<'py, PyTuple>>, Option<&'static str>)> {
    let py = value.py();
    let notes = match note_source(value)? {
        NoteSource::Missing => return Ok((None, None)),
        NoteSource::Unsupported => {
            return Ok((
                None,
                Some("exception notes cannot be safely copied without invoking custom state"),
            ));
        }
        NoteSource::List(notes) => notes,
    };
    let mut copied = Vec::new();
    let mut failure = None;
    for note in notes.iter().rev() {
        match super::saved::saved_text(&note, remaining)? {
            Some(text) => {
                copied.try_reserve(1).map_err(|_| super::memory_error(py))?;
                copied.push(text.into_any().unbind());
            }
            None => {
                failure = Some("not all original notes fit the bounded retained failure facts");
                break;
            }
        }
    }
    copied.reverse();
    Ok((Some(tuple_from_ready_vec(py, copied)?), failure))
}
fn stack(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<Option<Py<PyAny>>> {
    let traceback = attribute(value, c"__traceback__")?;
    if traceback.is_none() {
        return Ok(None);
    }
    let module = super::module(py, c"traceback")?;
    let frames = attribute(&module, c"walk_tb")?.call1((traceback,))?;
    let keywords = py_util::dict_new(py)?;
    keywords.set_item(
        PyString::from_bytes(py, b"capture_locals")?,
        py_util::bool_obj(py, false)?,
    )?;
    keywords.set_item(
        PyString::from_bytes(py, b"lookup_lines")?,
        py_util::bool_obj(py, false)?,
    )?;
    // StackSummary consumes walk_tb now. It stores source locations, not the
    // traceback, live frames or their locals; line formatting remains lazy.
    Ok(Some(
        attribute(&module, c"StackSummary")?
            .call_method(
                PyString::from_bytes(py, b"extract")?,
                (frames,),
                Some(&keywords),
            )?
            .unbind(),
    ))
}
fn fresh(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
    stage: Option<&str>,
    construction: &mut Construction<'_>,
) -> PyResult<(Py<ErrorInfo>, Option<Box<Native>>)> {
    let (message, native_display, code, is_server_error, native, additional, actual_stage) =
        if let Ok(error) = value.extract::<PyRef<'_, SQLAeroError>>() {
            let code = error
                .code()
                .map(|code| code.to_python(py).map(Bound::unbind))
                .transpose()?;
            let state = error.diagnostics.lock().map_err(|poison| {
                drop(poison);
                crate::errors::builtin_message::<PyRuntimeError>(
                    py,
                    "error diagnostic ownership is unavailable",
                )
            })?;
            let actual_stage = stage.or(state.stage);
            let snapshot = (|| {
                let native = state.native.as_ref().map(Native::try_clone).transpose()?;
                let mut additional = Vec::new();
                additional
                    .try_reserve_exact(state.additional.len())
                    .map_err(|_| ())?;
                additional.extend(state.additional.iter().map(|info| info.clone_ref(py)));
                Ok((native, additional))
            })();
            drop(state);
            let (native, additional) = snapshot.map_err(|()| error.diagnostic_oom(py))?;
            (
                error.message.clone_ref(py),
                true,
                code,
                error.is_server_error,
                native,
                additional,
                actual_stage
                    .map(|stage| py_util::copy_str(py, stage))
                    .transpose()?,
            )
        } else {
            (
                py_util::unicode_from_object(value.str()?.as_any())?.unbind(),
                false,
                None,
                None,
                None,
                Vec::new(),
                stage
                    .map(|stage| py_util::copy_str(py, stage))
                    .transpose()?,
            )
        };
    let os_errno = if value.is_instance_of::<pyo3::exceptions::PyOSError>() {
        let errno = attribute(value, c"errno")?;
        if errno.is_instance_of::<PyInt>() && !errno.is_instance_of::<PyBool>() {
            let (number, overflow) = py_util::int_with_overflow(&errno)?;
            if overflow == 0 {
                i32::try_from(number).ok()
            } else {
                None
            }
        } else {
            None
        }
    } else {
        native.as_ref().and_then(|native| native.os_errno)
    };
    let result = construction.object(ErrorInfo {
        stage: actual_stage,
        exception_type: Some(value.get_type().unbind()),
        native_type: native
            .as_ref()
            .and_then(|native| native.name)
            .map(|name| py_util::copy_str(py, name))
            .transpose()?,
        message,
        native_display,
        code,
        os_errno,
        is_server_error,
        edges: None,
        suppress_context: attribute(value, c"__suppress_context__")?
            .cast::<PyBool>()
            .map_err(|_| {
                super::builtin_message::<PyTypeError>(
                    py,
                    "exception suppress-context flag must be bool",
                )
            })?
            .is_true(),
        stack: stack(py, value)?,
        notes: notes(value)?.unbind(),
        additional_tuple: OnceLock::new(),
        formatted: OnceLock::new(),
    })?;
    if !additional.is_empty() {
        result.borrow_mut(py).edges_mut(py)?.additional = additional;
    }
    // The dynamic Python cause is read exactly once by the graph walk.
    Ok((result, native.and_then(|native| native.cause)))
}
/// Preserve the secondary's identity and intrinsic text without touching
/// its display, relationship or traceback hooks a second time.
pub(super) fn secondary(py: Python<'_>, error: &PyErr, stage: &str) -> PyResult<Py<ErrorInfo>> {
    match capture(py, error, Some(stage)) {
        Ok(info) => return Ok(info),
        Err(failure)
            if failure.is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
                || !failure.is_instance_of::<pyo3::exceptions::PyException>(py) =>
        {
            return Err(failure);
        }
        Err(_) => {}
    }
    let source = error.value(py).as_any();
    let library = source.extract::<PyRef<'_, SQLAeroError>>().ok();
    let (message, code, server) = if let Some(value) = &library {
        (
            value.message.clone_ref(py),
            value
                .code()
                .map(|number| number.to_python(py).map(Bound::unbind))
                .transpose()?,
            value.is_server_error,
        )
    } else {
        let text = super::intrinsic_argument_summary(source)?;
        let text = text.as_deref().unwrap_or("exception details unavailable");
        (
            PyString::from_bytes(py, text.as_bytes())?.unbind(),
            None,
            None,
        )
    };
    py_util::py_new(
        py,
        ErrorInfo {
            stage: Some(py_util::copy_str(py, stage)?),
            exception_type: Some(source.get_type().unbind()),
            native_type: None,
            message,
            native_display: library.is_some(),
            code,
            os_errno: None,
            is_server_error: server,
            edges: None,
            suppress_context: false,
            stack: None,
            notes: PyTuple::empty(py).unbind(),
            additional_tuple: OnceLock::new(),
            formatted: OnceLock::new(),
        },
    )
}

fn from_native(
    py: Python<'_>,
    native: &Native,
    construction: &mut Construction<'_>,
) -> PyResult<Py<ErrorInfo>> {
    let message = PyString::from_bytes(py, native.message.as_bytes())?.unbind();
    let cause = native
        .cause
        .as_deref()
        .map(|cause| from_native(py, cause, construction))
        .transpose()?;
    let result = construction.object(ErrorInfo {
        stage: None,
        exception_type: None,
        native_type: native
            .name
            .map(|name| py_util::copy_str(py, name))
            .transpose()?,
        native_display: false,
        message,
        code: None,
        os_errno: native.os_errno,
        is_server_error: None,
        edges: None,
        suppress_context: false,
        stack: None,
        notes: PyTuple::empty(py).unbind(),
        additional_tuple: OnceLock::new(),
        formatted: OnceLock::new(),
    })?;
    if let Some(cause) = cause {
        result.borrow_mut(py).edges_mut(py)?.cause = Some(cause);
    }
    Ok(result)
}

const RELATIONSHIPS: [&std::ffi::CStr; 2] = [c"__cause__", c"__context__"];
type StoredRelationships<'py> = [Option<Bound<'py, PyAny>>; 2];

fn stored_relationships<'py>(source: &Bound<'py, PyBaseException>) -> StoredRelationships<'py> {
    // SAFETY: source is a live BaseException. Both getters return an owned
    // reference when non-null.
    unsafe {
        [
            ffi::PyException_GetCause(source.as_ptr()),
            ffi::PyException_GetContext(source.as_ptr()),
        ]
        .map(|ptr| Bound::from_owned_ptr_or_opt(source.py(), ptr))
    }
}

/// Record the entire intrinsic graph before invoking display or relationship
/// callbacks. Every identity key is kept alive by its recorded inbound edge
/// or the borrowed root, even if a later callback unlinks that source.
fn relationship_baseline<'py>(
    root: &Bound<'py, PyBaseException>,
) -> PyResult<HashMap<usize, StoredRelationships<'py>>> {
    let py = root.py();
    let stored = stored_relationships(root);
    let mut baseline = HashMap::new();
    if stored.iter().all(Option::is_none) {
        return Ok(baseline);
    }

    baseline.try_reserve(1).map_err(|_| memory_error(py))?;
    baseline.insert(root.as_ptr() as usize, stored.clone());
    let mut pending = Vec::new();
    let mut current = Some(stored);
    let mut processed = 0usize;
    while let Some(stored) = current {
        processed += 1;
        if processed.is_multiple_of(64) {
            py.check_signals()?;
        }
        for source in stored.into_iter().flatten() {
            let Ok(source) = source.cast_into::<PyBaseException>() else {
                continue;
            };
            let address = source.as_ptr() as usize;
            if baseline.contains_key(&address) {
                continue;
            }
            baseline.try_reserve(1).map_err(|_| memory_error(py))?;
            pending.try_reserve(1).map_err(|_| memory_error(py))?;
            let stored = stored_relationships(&source);
            baseline.insert(address, stored.clone());
            pending.push(stored);
        }
        current = pending.pop();
    }
    Ok(baseline)
}

/// Capture actual Python relationships iteratively, before the originals leave
/// their handling boundary. Shared references and cycles keep their real edges.
pub(super) fn capture(
    py: Python<'_>,
    error: &PyErr,
    stage: Option<&str>,
) -> PyResult<Py<ErrorInfo>> {
    let root_value = error.value(py);
    let baseline = relationship_baseline(root_value)?;
    let root_source = root_value.as_any();
    let mut construction = Construction::new(py);
    let (root, native_cause) = fresh(py, root_source, stage, &mut construction)?;
    let root_address = root_source.as_ptr() as usize;
    let mut seen = HashMap::new();
    let mut pending = VecDeque::new();
    // Process the root on the stack. Leaf captures need no graph-work storage.
    let mut current = Some((root_source.clone(), root.clone_ref(py), native_cause));
    // Callbacks can create a never-ending sequence of fresh exceptions.
    // Bound new relationships independently of stored exception chains.
    const MAX_DYNAMIC_NODES: usize = 4_096;
    let mut dynamic_nodes = 0;
    let mut processed = 0;
    while let Some((original, info, native_cause)) = current {
        if processed % 64 == 0 {
            py.check_signals()?;
        }
        processed += 1;
        let stored = baseline.get(&(original.as_ptr() as usize));
        for (index, name) in RELATIONSHIPS.into_iter().enumerate() {
            let target = attribute(&original, name)?;
            if target.is_none() {
                if index == 0
                    && let Some(native) = native_cause.as_deref()
                {
                    let cause = from_native(py, native, &mut construction)?;
                    info.borrow_mut(py).edges_mut(py)?.cause = Some(cause);
                }
                continue;
            }
            if !stored
                .and_then(|stored| stored[index].as_ref())
                .is_some_and(|source| target.is(source))
            {
                dynamic_nodes += 1;
                if dynamic_nodes > MAX_DYNAMIC_NODES {
                    return Err(super::builtin_message::<PyRuntimeError>(
                        py,
                        "exception diagnostic graph exceeds its dynamic relationship limit",
                    ));
                }
            }
            if !target.is_instance_of::<PyBaseException>() {
                return Err(super::builtin_message::<PyTypeError>(
                    py,
                    "exception cause or context must be None or a BaseException instance",
                ));
            }
            // Keep every identity key alive until capture ends, including
            // temporary exceptions returned by dynamic relationship getters.
            if seen.is_empty() {
                seen.try_reserve(1).map_err(|_| memory_error(py))?;
                seen.insert(
                    root_address,
                    (root_source.clone().unbind(), root.clone_ref(py)),
                );
            }
            let address = target.as_ptr() as usize;
            let node = if let Some((_, node)) = seen.get(&address) {
                node.clone_ref(py)
            } else {
                seen.try_reserve(1).map_err(|_| memory_error(py))?;
                pending.try_reserve(1).map_err(|_| memory_error(py))?;
                let (node, native_cause) = fresh(py, &target, None, &mut construction)?;
                seen.insert(address, (target.clone().unbind(), node.clone_ref(py)));
                pending.push_back((target, node.clone_ref(py), native_cause));
                node
            };
            let mut value = info.borrow_mut(py);
            let edges = value.edges_mut(py)?;
            if index == 0 {
                edges.cause = Some(node);
            } else {
                edges.context = Some(node);
            }
        }
        // Release this work item before advancing, as in the previous queue loop.
        drop(info);
        drop(original);
        current = pending.pop_front();
    }
    construction.publish();
    // Source finalizers may call Python. Release the capture-only owners after
    // graph completion, outside Rust locks; snapshots do not retain sources.
    drop(seen);
    drop(baseline);
    Ok(root)
}

enum LabelStyle {
    Summary,
    QualifiedSummary,
    Traceback,
}

fn label(py: Python<'_>, info: &ErrorInfo, style: LabelStyle) -> PyResult<String> {
    let Some(typ) = &info.exception_type else {
        return py_util::copy_str(py, info.native_type.as_deref().unwrap_or("NativeError"));
    };
    // Read the type's own slots without dispatching to metaclass attribute
    // hooks. Borrow Unicode storage directly, including for str subclasses.
    let typ = typ.bind(py);
    let name = typ.qualname()?;
    let name = name.to_str()?;
    if matches!(style, LabelStyle::Summary) {
        return message(py, format_args!("{}", crate::preview::text(name)));
    }
    let module = typ.module()?;
    let module = module.to_str()?;
    match style {
        LabelStyle::Traceback if module == "builtins" => py_util::copy_str(py, name),
        LabelStyle::Traceback => message(py, format_args!("{module}.{name}")),
        _ if module == "builtins" => message(py, format_args!("{}", crate::preview::text(name))),
        _ => message(
            py,
            format_args!(
                "{}.{}",
                crate::preview::text(module),
                crate::preview::text(name)
            ),
        ),
    }
}

fn formatted_text_error(py: Python<'_>) -> PyErr {
    super::builtin_message::<PyTypeError>(py, "diagnostic formatting must return str")
}

fn format_traceback(py: Python<'_>, root: &Bound<'_, ErrorInfo>) -> PyResult<Option<Py<PyString>>> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(root.clone().unbind());
    let mut cyclic = false;
    let mut has_frames = false;
    while let Some(info) = current {
        if chain.len() % 64 == 0 {
            py.check_signals()?;
        }
        seen.try_reserve(1).map_err(|_| memory_error(py))?;
        if !seen.insert(info.as_ptr() as usize) {
            cyclic = true;
            break;
        }
        let value = info.borrow(py);
        let (next, relation) = if let Some(cause) = value.cause(py) {
            (
                Some(cause),
                "\nThe above exception was the direct cause of the following exception:\n\n",
            )
        } else if !value.suppress_context
            && let Some(context) = value.context(py)
        {
            (
                Some(context),
                "\nDuring handling of the above exception, another exception occurred:\n\n",
            )
        } else {
            (None, "")
        };
        has_frames |= value.stack.is_some();
        drop(value);
        chain.try_reserve(1).map_err(|_| memory_error(py))?;
        chain.push((info, relation));
        current = next;
    }
    if !has_frames {
        return Ok(None);
    }
    let mut lines: Vec<Py<PyAny>> = Vec::new();
    let mut push_line = |line| -> PyResult<()> {
        if lines.len().is_multiple_of(64) {
            py.check_signals()?;
        }
        lines.try_reserve(1).map_err(|_| memory_error(py))?;
        lines.push(line);
        Ok(())
    };
    if cyclic {
        push_line(
            PyString::from_bytes(py, b"[cycle in captured exception chain]\n")?
                .into_any()
                .unbind(),
        )?;
    }
    let mut first = true;
    for (info, relation) in chain.into_iter().rev() {
        if !first && !relation.is_empty() {
            push_line(
                PyString::from_bytes(py, relation.as_bytes())?
                    .into_any()
                    .unbind(),
            )?;
        }
        first = false;
        let value = info.borrow(py);
        let stack = value.stack.as_ref().map(|stack| stack.clone_ref(py));
        let body = value.message.clone_ref(py);
        let native_display = value.native_display;
        let code = value.code.as_ref().map(|code| code.clone_ref(py));
        let server = value.is_server_error;
        let notes = value.notes.clone_ref(py);
        let name = PyString::from_bytes(py, label(py, &value, LabelStyle::Traceback)?.as_bytes())?;
        drop(value);
        let display = if native_display {
            let code = code
                .as_ref()
                .map(|code| py_util::SignedInteger::from_python(code.bind(py).as_any()))
                .transpose()?;
            super::native_display(body.bind(py), code.as_ref(), server)?
        } else {
            body.into_bound(py)
        };
        if let Some(stack) = stack {
            push_line(
                PyString::from_bytes(py, b"Traceback (most recent call last):\n")?
                    .into_any()
                    .unbind(),
            )?;
            for line in stack
                .bind(py)
                .call_method0(PyString::from_bytes(py, b"format")?)?
                .try_iter()?
            {
                push_line(py_util::unicode_from_object(&line?)?.into_any().unbind())?;
            }
        }
        push_line(
            PyString::from_bytes(py, b"{}: {}\n")?
                .call_method1(PyString::from_bytes(py, b"format")?, (name, display))?
                .cast_into::<PyString>()
                .map_err(|_| formatted_text_error(py))?
                .into_any()
                .unbind(),
        )?;
        for note in notes.bind(py).iter() {
            push_line(
                PyString::from_bytes(py, b"{}\n")?
                    .call_method1(PyString::from_bytes(py, b"format")?, (note,))?
                    .cast_into::<PyString>()
                    .map_err(|_| formatted_text_error(py))?
                    .into_any()
                    .unbind(),
            )?;
        }
    }
    Ok(Some(
        PyString::from_bytes(py, b"")?
            .call_method1(
                PyString::from_bytes(py, b"join")?,
                (tuple_from_ready_vec(py, lines)?,),
            )?
            .cast_into::<PyString>()
            .map_err(|_| formatted_text_error(py))?
            .unbind(),
    ))
}

impl ErrorInfo {
    fn display_code<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyString>>> {
        self.code
            .as_ref()
            .map(|code| {
                let value = py_util::SignedInteger::from_python(code.bind(py).as_any())?;
                let text = super::code_text(py, &value)?;
                PyString::from_bytes(py, text.as_bytes())
            })
            .transpose()
    }
}

#[pymethods]
impl ErrorInfo {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "ErrorInfo objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    /// Reliable handling stage, or None when no stage was recorded.
    #[getter]
    fn stage(&self) -> Option<&str> {
        self.stage.as_deref()
    }
    /// Actual Python exception class; pure Rust source nodes return None.
    #[getter]
    fn exception_type(&self, py: Python<'_>) -> Option<Py<PyType>> {
        self.exception_type
            .as_ref()
            .map(|value| value.clone_ref(py))
    }
    /// Reliable native type name, when known; not a stable matching key.
    #[getter]
    fn native_type(&self) -> Option<&str> {
        self.native_type.as_deref()
    }
    /// Original node message captured without changing the primary arguments.
    #[getter]
    fn message(&self, py: Python<'_>) -> Py<PyString> {
        self.message.clone_ref(py)
    }
    /// This node's actual library code, or None for an unnumbered node.
    #[getter]
    fn code(&self, py: Python<'_>) -> Option<Py<PyInt>> {
        self.code.as_ref().map(|value| value.clone_ref(py))
    }
    /// Actual OS error number of this node alone, when one was recorded.
    #[getter]
    fn os_errno(&self) -> Option<i32> {
        self.os_errno
    }
    /// This library node's declared source, or None when not declared.
    #[getter]
    fn is_server_error(&self) -> Option<bool> {
        self.is_server_error
    }
    /// Independent explicit cause; shared and cyclic relationships are retained.
    #[getter]
    fn cause(&self, py: Python<'_>) -> Option<Py<Self>> {
        self.edges
            .as_ref()
            .and_then(|edges| edges.cause.as_ref())
            .map(|value| value.clone_ref(py))
    }
    /// Actual implicit Python context, even when suppressed from display.
    #[getter]
    fn context(&self, py: Python<'_>) -> Option<Py<Self>> {
        self.edges
            .as_ref()
            .and_then(|edges| edges.context.as_ref())
            .map(|value| value.clone_ref(py))
    }
    /// Original Python context-display suppression flag.
    #[getter]
    fn suppress_context(&self) -> bool {
        self.suppress_context
    }
    /// Frozen notes in original order, independent of later exception changes.
    #[getter]
    fn notes(&self, py: Python<'_>) -> Py<PyTuple> {
        self.notes.clone_ref(py)
    }
    /// Captured independent later failures, in actual order; cached as a tuple.
    #[getter]
    fn additional_errors(slf: &Bound<'_, Self>) -> PyResult<Py<PyTuple>> {
        let py = slf.py();
        let info = slf.borrow();
        let tuple = py_util::once_try_init(&info.additional_tuple, || {
            let additional = info
                .edges
                .as_ref()
                .map_or(&[][..], |edges| edges.additional.as_slice());
            let mut values = Vec::new();
            values
                .try_reserve_exact(additional.len())
                .map_err(|_| memory_error(py))?;
            values.extend(
                additional
                    .iter()
                    .map(|value| value.clone_ref(py).into_any()),
            );
            tuple_from_ready_vec(py, values).map(Bound::unbind)
        })?;
        Ok(tuple.clone_ref(py))
    }
    /// Captured Python traceback/chain text, formatted once without live frames.
    #[getter]
    fn traceback(slf: &Bound<'_, Self>) -> PyResult<Option<Py<PyString>>> {
        let py = slf.py();
        let info = slf.borrow();
        let formatted = py_util::once_try_init(&info.formatted, || format_traceback(py, slf))?;
        Ok(formatted.as_ref().map(|value| value.clone_ref(py)))
    }
    fn __str__(&self, py: Python<'_>) -> PyResult<Py<PyString>> {
        let escaped = self.message.bind(py).repr()?;
        let length = super::saved::unicode_length(&escaped)?;
        // SAFETY: repr produced a live exact Unicode string enclosed by two
        // quotes. CPython copies this in-bounds interior or reports its actual
        // error; no infallible temporary slice or index objects are needed.
        let content = unsafe {
            Bound::<PyAny>::from_owned_ptr_or_err(
                py,
                pyo3::ffi::PyUnicode_Substring(escaped.as_ptr(), 1, length as isize - 1),
            )?
        };
        let name = PyString::from_bytes(py, label(py, self, LabelStyle::Summary)?.as_bytes())?;
        let stage = self
            .stage
            .as_deref()
            .map(|value| PyString::from_bytes(py, value.as_bytes()))
            .transpose()?;
        Ok(
            PyString::from_bytes(py, b"{} [stage={}, code={}, is_server_error={}]: {}")?
                .call_method1(
                    PyString::from_bytes(py, b"format")?,
                    (
                        name,
                        stage,
                        self.display_code(py)?,
                        self.is_server_error,
                        content,
                    ),
                )?
                .cast_into::<PyString>()
                .map_err(|_| formatted_text_error(py))?
                .unbind(),
        )
    }
    fn __repr__(&self, py: Python<'_>) -> PyResult<Py<PyString>> {
        let name = if self.exception_type.is_some() {
            label(py, self, LabelStyle::QualifiedSummary)?
        } else {
            py_util::copy_str(py, "None")?
        };
        let exception_type = PyString::from_bytes(py, name.as_bytes())?;
        let stage = self
            .stage
            .as_deref()
            .map(|value| PyString::from_bytes(py, value.as_bytes()))
            .transpose()?;
        let native_type = self
            .native_type
            .as_deref()
            .map(|value| PyString::from_bytes(py, value.as_bytes()))
            .transpose()?;
        let os_errno = self
            .os_errno
            .map(|value| py_util::int_i64(py, i64::from(value)))
            .transpose()?;
        Ok(PyString::from_bytes(py, b"ErrorInfo(stage={!r}, exception_type={}, native_type={!r}, code={}, os_errno={}, is_server_error={}, message={!r})")?
            .call_method1(PyString::from_bytes(py, b"format")?, (stage, exception_type, native_type, self.display_code(py)?, os_errno, self.is_server_error, self.message.bind(py)))?
            .cast_into::<PyString>().map_err(|_| formatted_text_error(py))?.unbind())
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.exception_type)?;
        visit.call(&self.message)?;
        if let Some(edges) = &self.edges {
            visit.call(&edges.cause)?;
            visit.call(&edges.context)?;
            for error in &edges.additional {
                visit.call(error)?;
            }
        }
        visit.call(&self.stack)?;
        visit.call(&self.notes)?;
        if let Some(value) = self.additional_tuple.get() {
            visit.call(value)?;
        }
        if let Some(value) = self.formatted.get() {
            visit.call(value)?;
        }
        Ok(())
    }
    fn __clear__(&mut self) {
        self.exception_type = None;
        self.release_edges();
        self.stack = None;
        self.formatted.take();
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use pyo3::types::{PyWeakrefMethods, PyWeakrefReference};

    enum Shape {
        Cause,
        CachedAdditional,
        Wide,
    }

    struct Graph {
        root: Py<ErrorInfo>,
        refs: Vec<Py<PyWeakrefReference>>,
    }

    impl Graph {
        fn new(py: Python<'_>, shape: Shape) -> Self {
            let native = Native {
                name: None,
                message: String::new(),
                os_errno: None,
                cause: None,
            };
            let mut construction = Construction::new(py);
            let mut root = from_native(py, &native, &mut construction).unwrap();
            assert!(root.borrow(py).edges.is_none());
            for _ in 0..20_000 {
                let parent = from_native(py, &native, &mut construction).unwrap();
                let mut value = parent.borrow_mut(py);
                let edges = value.edges_mut(py).unwrap();
                match shape {
                    Shape::Cause | Shape::Wide => edges.cause = Some(root),
                    Shape::CachedAdditional => edges.additional.push(root),
                }
                drop(value);
                root = parent;
            }
            if matches!(shape, Shape::Wide) {
                let mut value = root.borrow_mut(py);
                let edges = value.edges_mut(py).unwrap();
                edges.context = Some(construction.nodes[10_000].clone_ref(py));
                // Each sibling queues a separate box while the root is draining.
                for _ in 0..512 {
                    let child = from_native(py, &native, &mut construction).unwrap();
                    let leaf = from_native(py, &native, &mut construction).unwrap();
                    child.borrow_mut(py).edges_mut(py).unwrap().cause = Some(leaf);
                    edges.additional.push(child);
                }
            }
            construction.publish();
            let mut refs = Vec::new();
            for node in &construction.nodes {
                if matches!(shape, Shape::CachedAdditional) {
                    ErrorInfo::additional_errors(node.bind(py)).unwrap();
                }
                refs.push(PyWeakrefReference::new(node.bind(py)).unwrap().unbind());
            }
            Self { root, refs }
        }

        fn release(self, py: Python<'_>) {
            drop(self.root);
            assert!(self.refs.iter().all(|r| r.bind(py).upgrade().is_none()));
            DRAIN.with(|drain| {
                assert!(!drain.active.get());
                assert!(ManuallyDrop::into_inner(drain.head.take()).is_none());
            });
        }
    }

    fn small_stack(run: impl FnOnce() + Send + 'static) {
        Python::initialize();
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(run)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn cached_additional_chain_drops_on_a_small_stack() {
        small_stack(|| Python::attach(|py| Graph::new(py, Shape::CachedAdditional).release(py)));
    }

    #[test]
    fn drain_reuses_owned_storage_and_recovers_on_unwind() {
        small_stack(|| {
            Python::attach(|py| {
                let graph = Graph::new(py, Shape::Wide);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    DRAIN.with(|drain| {
                        drain.active.set(true);
                        let _guard = DrainGuard(drain);
                        graph.root.borrow_mut(py).__clear__();
                        panic!("unwind with pending edges");
                    });
                }));
                assert!(result.is_err());
                graph.release(py);
                for shape in [
                    Shape::Cause,
                    Shape::CachedAdditional,
                    Shape::Wide,
                    Shape::Cause,
                ] {
                    Graph::new(py, shape).release(py);
                }
            })
        });
    }

    #[test]
    fn drain_survives_both_tls_registration_orders() {
        use std::sync::mpsc;

        struct Owner(Cell<Option<(Graph, mpsc::Sender<()>)>>);
        impl Drop for Owner {
            fn drop(&mut self) {
                if let Some((graph, done)) = self.0.take() {
                    Python::attach(|py| graph.release(py));
                    done.send(()).unwrap();
                }
            }
        }
        thread_local! {
            static OWNER: Owner = const { Owner(Cell::new(None)) };
        }
        assert!(!std::mem::needs_drop::<Drain>());
        for owner_first in [true, false] {
            let (done, released) = mpsc::channel();
            small_stack(move || {
                if owner_first {
                    OWNER.with(|_| ());
                }
                Python::attach(|py| {
                    Graph::new(py, Shape::Cause).release(py);
                    OWNER.with(|owner| owner.0.set(Some((Graph::new(py, Shape::Cause), done))));
                });
            });
            // Joining a Rust thread need not wait for its TLS destructors.
            released
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
        }
    }
}
