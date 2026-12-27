#![deny(unsafe_code)]
//! Loop-owned binding, result publication and suspended stream state.
use super::*;
use crate::{
    async_bridge::{self, Operation, Step},
    async_connection::{AsyncConnection, Job, Kind},
    connection::{self, CommandRole, ConnectionState, FailureOutcome},
    reader::StreamRows,
};
use pyo3::{exceptions::PyStopAsyncIteration, types::PyTuple};
use sqlaero_core::{
    protocol::{
        framing::WireError,
        local_infile::{LocalError, Source},
    },
    result::text::StreamEvent,
    session::{
        query::QueryError,
        shared::{Connection as Native, OwnedCommand, OwnedLease},
    },
    transport::asynchronous::{AsyncBlockingGate, CancelGate},
};
use std::{
    num::NonZeroUsize,
    sync::{Arc, atomic::Ordering::SeqCst},
    time::Instant,
};

type Core = CursorCore<AsyncConnection>;
pub(crate) struct Selection {
    format: CursorFormat,
    streaming: bool,
    prepared: bool,
}
impl Selection {
    pub(crate) fn parse(
        conn: &Bound<'_, AsyncConnection>,
        cursor: Option<&Bound<'_, PyAny>>,
        streaming: Option<&Bound<'_, PyAny>>,
        prepared: Argument<'_>,
    ) -> PyResult<Self> {
        let (format, streaming) = ConnectionState::selector(conn.py(), cursor, streaming)?;
        let prepared = prepared
            .0
            .as_ref()
            .map_or(Ok(false), |v| config::boolean(v, "prepared"))?;
        conn.get().open(conn.py())?;
        Ok(Self {
            format,
            streaming,
            prepared,
        })
    }
}
fn flag(py: Python<'_>, value: bool) -> PyResult<Bound<'_, PyAny>> {
    crate::py_util::bool_obj(py, value).map(Bound::into_any)
}

fn optional<'py>(py: Python<'py>, value: Option<Bound<'py, PyAny>>) -> Bound<'py, PyAny> {
    value.unwrap_or_else(|| py.None().into_bound(py))
}

macro_rules! async_cursor_api {
    ($($option:tt),* $(,)?) => {
        async_cursor_api!(@classes [$($option),*];
            (AsyncCursor,Tuple,false),
            (AsyncDictCursor,Dict,false),
            (AsyncArrowCursor,Arrow,false),
            (AsyncPandasCursor,Pandas,false),
            (AsyncPolarsCursor,Polars,false),
            (AsyncSSCursor,Tuple,true),
            (AsyncSSDictCursor,Dict,true),
            (AsyncSSArrowCursor,Arrow,true),
            (AsyncSSPandasCursor,Pandas,true),
            (AsyncSSPolarsCursor, Polars, true)
        );
    };
    (@classes $options:tt;$(($class:ident,$format:ident,$stream:literal)),*)=>{
        pub(crate) fn register(module:&Bound<'_,PyModule>)->PyResult<()> {
            $(crate::register_private::<$class>(module)?;)*
            Ok(())
        }
        pub(crate) fn selector(py:Python<'_>,value:&Bound<'_,PyAny>)->Option<(CursorFormat,bool)>{
            $(if value.is(py.get_type::<$class>()){return Some((CursorFormat::$format,$stream));})*
            None
        }
        fn parts<'a>(cursor: &'a Bound<'_, PyAny>) -> PyResult<Parts<'a>> {
            $(if let Ok(cursor) = cursor.cast::<$class>() {
                let cursor = cursor.get();
                return Ok(Parts { core: &cursor.core, live: &cursor.live });
            })*
            Err(invalid(cursor.py()))
        }
        impl Selection {
            pub(crate) fn create(&self,connection:&Bound<'_,AsyncConnection>,preflight:bool)->PyResult<Py<PyAny>>{
                let py=connection.py();
                let options=connection.get().runtime(py)?.options;
                let types=connection.get().output_types().clone_ref(py);
                if preflight { self.format.preflight(py,options,&types)?; }
                let core=Arc::new(Core::with_format(connection.clone().unbind(),types,options,self.format,self.streaming,self.prepared));
                let live=Arc::default();
                match (self.format,self.streaming) {
                    $((CursorFormat::$format,$stream)=>Ok(crate::py_util::py_new(py,$class{core,live})?.into_any()),)*
                }
            }
        }
        $(async_cursor_api!(@impl $class;$options);)*
    };
    (@impl $class:ident;[$(($name:ident,$set:ident,$doc:literal)),*])=>{
        /// Loop-bound asynchronous cursor with independent result state.
        #[pyclass(frozen, module = "sqlaero")]
        struct $class {
            core: Arc<Core>,
            live: Arc<Suspended>,
        }
        #[pymethods]
        impl $class {
            /// Preview bound SQL locally without changing the read position.
            #[pyo3(signature=(sql,args=Argument::default(),*,many=Argument::default(),itemize=Argument::default()))]
            #[pyo3(text_signature = "($self, sql, args=..., *, many=False, itemize=True)")]
            fn mogrify<'py>(
                &self,
                py: Python<'py>,
                sql: &Bound<'py, PyAny>,
                args: Argument<'py>,
                many: Argument<'_>,
                itemize: Argument<'_>,
            ) -> PyResult<Bound<'py, PyAny>> {
                self.core.mogrify(py, sql, args, many, itemize, true)
            }
            $(
                #[getter]
                #[doc = $doc]
                fn $name(&self, py: Python<'_>) -> PyResult<bool> {
                    self.core.decode_option(py, |options| options.$name)
                }
                #[setter]
                fn $set(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                    self.core
                        .set_decode_option(py, value, stringify!($name), |options, value| {
                            options.$name = value
                        })
                }
            )*
            /// Output parameters of the current CALL, or None when unavailable.
            #[getter]
            fn call_output_params<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.call_output_params(py)
            }
            /// Total row count for the batch, or None when unknown.
            #[getter]
            fn batch_row_count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.batch_row_count(py)
            }
            /// Whether the cursor is closed.
            #[getter]
            fn closed(&self, py: Python<'_>) -> bool {
                self.core.effectively_closed(py)
            }
            /// Fixed native prepared-execution policy selected at creation.
            /// This is readable after close and does not imply an active handle.
            #[getter]
            fn prepared(&self) -> bool {
                self.core.prepared()
            }
            /// Positive fetchmany default (PEP 249 rows: 1, columnar: 10_000).
            /// Reduce it to fit result_memory_limit and total_result_memory_limit.
            #[getter]
            fn arraysize(&self, py: Python<'_>) -> PyResult<Py<PyInt>> {
                self.core.arraysize(py)
            }
            #[setter]
            fn set_arraysize(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                self.core.set_arraysize(py, value)
            }
            /// PEP 249 row count, or -1 if not known. Readable after close.
            #[getter]
            fn rowcount<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.rowcount(py)
            }
            /// Actual row count, or None if unknown; alias of affected_rows.
            #[getter]
            fn row_count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.row_count(py)
            }
            /// Actual affected/result row count, or None if unknown.
            #[getter]
            fn affected_rows<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.affected_rows(py)
            }
            /// Actual current-result insert ID, or None; no ID range is inferred.
            #[getter]
            fn lastrowid<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.lastrowid(py)
            }
            /// Alias of lastrowid, reliably readable after close.
            #[getter]
            fn last_row_id<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.last_row_id(py)
            }
            /// Actual current-result warning count, or None when unknown.
            /// Readable after close; no warning history is accumulated.
            #[getter]
            fn warning_count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.warning_count(py)
            }
            /// Immutable current-result metadata, available lazily after close.
            #[getter]
            fn columns(&self, py: Python<'_>) -> PyResult<Py<metadata::Columns>> {
                self.core.columns(py)
            }
            /// Seven-field PEP 249 metadata, or None without a row result.
            #[getter]
            fn description<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.description(py)
            }

            fn __traverse__(
                &self,
                visit: pyo3::class::PyVisit<'_>,
            ) -> Result<(), pyo3::class::PyTraverseError> {
                self.core.traverse(visit)
            }
            fn __clear__(&self) {
                self.core.clear();
                self.core.retire();
                let old = lock(&self.live.state).take();
                drop(old);
            }
            fn __repr__(&self) -> &'static str {
                concat!(stringify!($class), "()")
            }
            fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
                crate::py_util::no_pickle(py, concat!(stringify!($class), " objects cannot be pickled"))
            }

            fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
                self.__reduce__(py)
            }
            fn __aiter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
                slf.core.connection.get().check(slf.py())?;
                Ok(slf)
            }
            /// Enter the open cursor context.
            fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                CursorFlow::start(slf.as_any(), "enter", [], None)
            }
            /// Close the cursor and preserve the primary exception.
            #[pyo3(signature = (typ, value, traceback, /))]
            fn __aexit__<'py>(
                slf: &Bound<'py, Self>,
                typ: &Bound<'py, PyAny>,
                value: &Bound<'py, PyAny>,
                traceback: &Bound<'py, PyAny>,
            ) -> PyResult<Bound<'py, PyAny>> {
                let _ = (typ, traceback);
                CursorFlow::start(slf.as_any(), "close", [], Some(value))
            }
            /// Execute bound SQL and return the first-result count when known.
            #[pyo3(text_signature = "($self, sql, args=..., *, many=False, itemize=True)")]
            #[pyo3(signature=(sql, args=Argument::default(), *, many=Argument::default(), itemize=Argument::default()))]
            fn execute<'py>(
                slf: &Bound<'py, Self>,
                sql: &Bound<'py, PyAny>,
                args: Argument<'py>,
                many: Argument<'py>,
                itemize: Argument<'py>,
            ) -> PyResult<Bound<'py, PyAny>> {
                let py = slf.py();
                CursorFlow::start(slf.as_any(), "execute", [
                    sql.clone(),
                    flag(py, args.0.is_some())?,
                    optional(py, args.0),
                    flag(py, many.0.is_some())?,
                    optional(py, many.0),
                    flag(py, itemize.0.is_some())?,
                    optional(py, itemize.0),
                ], None)
            }
            /// Execute a batch and return its first result count when known.
            #[pyo3(signature=(sql, args))]
            fn executemany<'py>(
                slf: &Bound<'py, Self>,
                sql: &Bound<'py, PyAny>,
                args: &Bound<'py, PyAny>,
            ) -> PyResult<Bound<'py, PyAny>> {
                let present = crate::py_util::bool_obj(slf.py(), true)?.into_any();
                CursorFlow::start(slf.as_any(), "executemany", [
                    sql.clone(),
                    present.clone(),
                    args.clone(),
                    present.clone(),
                    present.clone(),
                    present.clone(),
                    present,
                ], None)
            }
            /// Upload a local file or bytes using one LOAD DATA LOCAL request.
            #[pyo3(text_signature = "($self, sql, source, args=...)")]
            #[pyo3(signature=(sql, source, args=Argument::default()))]
            fn load_local<'py>(
                slf: &Bound<'py, Self>,
                sql: &Bound<'py, PyAny>,
                source: &Bound<'py, PyAny>,
                args: Argument<'py>,
            ) -> PyResult<Bound<'py, PyAny>> {
                let py = slf.py();
                CursorFlow::start(slf.as_any(), "load_local", [
                    sql.clone(),
                    flag(py, args.0.is_some())?,
                    optional(py, args.0),
                    source.clone(),
                ], None)
            }
            /// Call a stored procedure and retain confirmed OUT/INOUT values.
            #[pyo3(text_signature = "($self, proc_name, args=(), *, database=None, parameter_modes=None)")]
            #[pyo3(signature=(proc_name, args=Argument::default(), *, database=None, parameter_modes=None))]
            fn callproc<'py>(
                slf: &Bound<'py, Self>,
                proc_name: &Bound<'py, PyAny>,
                args: Argument<'py>,
                database: Option<&Bound<'py, PyAny>>,
                parameter_modes: Option<&Bound<'py, PyAny>>,
            ) -> PyResult<Bound<'py, PyAny>> {
                let py = slf.py();
                CursorFlow::start(slf.as_any(), "callproc", [
                    proc_name.clone(),
                    flag(py, args.0.is_some())?,
                    optional(py, args.0),
                    optional(py, database.cloned()),
                    optional(py, parameter_modes.cloned()),
                ], None)
            }
            /// Move by relative offset or absolute index within the current result.
            #[pyo3(signature=(value, mode=Argument::default()), text_signature = "($self, value, mode='relative')")]
            fn scroll<'py>(
                slf: &Bound<'py, Self>,
                value: &Bound<'py, PyAny>,
                mode: Argument<'py>,
            ) -> PyResult<Bound<'py, PyAny>> {
                let mode = match mode.0 {
                    Some(mode) => mode,
                    None => PyString::from_bytes(slf.py(), b"relative")?.into_any(),
                };
                if !slf.get().core.streaming {
                    let method = PyString::from_bytes(slf.py(), b"scroll")?;
                    return async_bridge::hook(slf.py(), b"_local")?.call1((slf, method, value, mode));
                }
                CursorFlow::start(slf.as_any(), "scroll", [value.clone(), mode], None)
            }
            /// Fetch up to size rows, using arraysize when size is None.
            #[pyo3(signature=(size=None))]
            fn fetchmany<'py>(
                slf: &Bound<'py, Self>,
                size: Option<&Bound<'py, PyAny>>,
            ) -> PyResult<Bound<'py, PyAny>> {
                if !slf.get().core.streaming {
                    let method = PyString::from_bytes(slf.py(), b"fetchmany")?;
                    return async_bridge::hook(slf.py(), b"_local")?.call1((slf, method, size));
                }
                CursorFlow::start(slf.as_any(), "fetchmany", [optional(slf.py(), size.cloned())], None)
            }
            /// Fetch one row or one columnar record.
            fn fetchone<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                if !slf.get().core.streaming {
                    let method = PyString::from_bytes(slf.py(), b"fetchone")?;
                    return async_bridge::hook(slf.py(), b"_local")?.call1((slf, method));
                }
                CursorFlow::start(slf.as_any(), "fetchone", [], None)
            }
            /// Fetch all remaining rows in the selected format.
            fn fetchall<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                if !slf.get().core.streaming {
                    let method = PyString::from_bytes(slf.py(), b"fetchall")?;
                    return async_bridge::hook(slf.py(), b"_local")?.call1((slf, method));
                }
                CursorFlow::start(slf.as_any(), "fetchall", [], None)
            }
            /// Close the cursor and release any active stream.
            fn close<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                CursorFlow::start(slf.as_any(), "close", [], None)
            }
            /// Advance to the next result set or return None.
            fn nextset<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                CursorFlow::start(slf.as_any(), "nextset", [], None)
            }
            /// Return the next row or columnar batch, or raise StopAsyncIteration.
            fn __anext__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                if !slf.get().core.streaming {
                    let method = PyString::from_bytes(slf.py(), b"__anext__")?;
                    return async_bridge::hook(slf.py(), b"_local")?.call1((slf, method));
                }
                CursorFlow::start(slf.as_any(), "__anext__", [], None)
            }
        }

    };
}
cursor_options!(async_cursor_api);
fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

use crate::call::flow::{Failure, Flow, Policy};
use sqlaero_core::{
    protocol::{StatusFlags, prepared::Prepare},
    session::query::Managed,
};
use std::sync::atomic::AtomicBool;

pub(crate) enum Event {
    Buffered(Response),
    Stream(StreamEvent),
    Output(StatusFlags),
}
enum Command {
    Upload(Option<Query>),
    Sql(Query, bool),
    Call(Flow),
    Prepare(Prepare, binding::PreparedTemplate),
    Refresh(Query),
}
const RETAINED_PREFIX: &str = "The streaming prefix and read position were retained. Retry with a smaller fetch or release other result owners. No query was replayed.";

impl Command {
    fn has_deferred_pause(&self) -> bool {
        match self {
            Self::Sql(query, true) => query.has_deferred_pause(),
            Self::Call(flow) => flow.has_deferred_pause(),
            _ => false,
        }
    }

    fn query(&mut self) -> Option<(&mut Query, bool, bool, bool)> {
        match self {
            Self::Upload(_) => None,
            Self::Sql(query, stream) => Some((query, *stream, false, true)),
            Self::Call(flow) => Some(flow.async_query()),
            Self::Refresh(query) => Some((query, false, false, false)),
            Self::Prepare(..) => None,
        }
    }
    fn finished(&self) -> bool {
        match self {
            Self::Sql(q, _) | Self::Refresh(q) => q.is_finished(),
            Self::Call(flow) => flow.is_finished(),
            Self::Prepare(..) | Self::Upload(_) => true,
        }
    }
}
// Between protocol events the loop holds the same lease, including its
// cancellation ticket. Dropping an unclaimed delivery settles it immediately.
// An unfinished response cannot survive loss of its OwnedCommand.
struct Permit {
    lease: Option<OwnedLease>,
    cleanup: Option<Arc<AtomicBool>>,
    settling: Arc<AtomicBool>,
}
impl Permit {
    fn acquire(
        py: Python<'_>,
        conn: &AsyncConnection,
        owner: Option<&Arc<OwnedCommand>>,
    ) -> PyResult<Self> {
        let (lease, settling) = conn.acquire_owned(py, Kind::Initialize, owner)?;
        Ok(Self {
            lease: Some(lease),
            cleanup: None,
            settling,
        })
    }
    fn finish(&mut self, py: Python<'_>) -> PyResult<Option<Arc<OwnedCommand>>> {
        self.lease
            .take()
            .ok_or_else(|| invalid(py))?
            .finish()
            .map_err(|e| errors::query(py, e))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            if std::thread::panicking() {
                lease.slot().retire_failed();
            } else if self.cleanup.as_ref().is_some_and(|flag| flag.load(SeqCst)) {
                lease.slot().cancel();
            } else {
                let _ = lease.finish();
            }
        }
    }
}
// The native task takes one query step to its next delivery boundary.
// Python input continuations and result conversion stay with the loop driver.
pub(crate) struct Work {
    reply: Box<Option<Reply>>,
    native: Arc<Native>,
    lease: OwnedLease,
    settling: Arc<AtomicBool>,
    command: Command,
    budget: IoBudget,
    limit: usize,
    rows: NonZeroUsize,
    skip: usize,
    slots: Arc<AtomicBool>,
    flush: bool,
    input: Option<crate::local::Input>,
}
enum Delivered {
    Event(Event),
    Prepared(sqlaero_core::protocol::prepared::Statement),
    Skipped,
}
pub(crate) struct Reply {
    permit: Permit,
    command: Command,
    budget: IoBudget,
    result: Result<Delivered, QueryError>,
    skipped: usize,
    recovered: Option<CommandConfirmation>,
    outcome: FailureOutcome,
    codec: Option<OutputCodec>,
}
/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<CursorStep>(py)?;
    crate::class_type::<Received>(py)?;
    crate::class_type::<Driver>(py)?;
    Ok(())
}

#[pyclass(module = "sqlaero._sqlaero")]
struct Received {
    reply: Box<Option<Reply>>,
}
impl Reply {
    pub(crate) fn deliver(reply: Box<Option<Self>>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(crate::py_util::py_new(py, Received { reply })?.into_any())
    }
}
fn malformed() -> QueryError {
    WireError::Malformed("invalid asynchronous cursor state").into()
}
fn invalid(py: Python<'_>) -> PyErr {
    errors::internal_state(py, "invalid asynchronous cursor state")
}
fn publish(
    native: &Native,
    limit: usize,
    completion: &sqlaero_core::protocol::OkPacket<'_>,
) -> Result<(), QueryError> {
    let reference = {
        let mut facts = native.lock_facts()?;
        connection::apply_completion(&mut facts, completion, limit)?
    };
    if let Some(context) = reference {
        native
            .remember_context(context)
            .map_err(|_| WireError::Poisoned)?;
    }
    Ok(())
}
impl Work {
    pub(crate) async fn drive(
        mut self,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> Box<Option<Reply>> {
        let mut codec = None;
        let requested = self.skip;
        let result = self.exchange(gate, cancel, &mut codec).await;
        if let Command::Call(flow) = &mut self.command {
            if flow.touches_slots()
                && flow.async_query().0.progress()
                    != sqlaero_core::session::query::RequestProgress::NotSent
            {
                self.slots.store(true, SeqCst);
            }
            if flow.clearing_slots()
                && flow.async_query().0.is_finished()
                && matches!(
                    &result,
                    Ok(Delivered::Event(
                        Event::Buffered(Response::Command(_))
                            | Event::Stream(StreamEvent::End {
                                total_rows: None,
                                ..
                            })
                    ))
                )
            {
                self.slots.store(false, SeqCst);
            }
        }
        let mut recovered = None;
        let mut outcome = FailureOutcome::NotSent;
        if result
            .as_ref()
            .is_err_and(|e| !matches!(e, QueryError::Paused(_)))
        {
            if let Some((query, _, _, public)) = self.command.query() {
                if query.received_server_err() {
                    connection::record_server_error(
                        &self.native,
                        if public {
                            CommandRole::UserSql
                        } else {
                            CommandRole::InternalControl
                        },
                    );
                    outcome = FailureOutcome::ServerErr;
                } else {
                    let confirmed = query.take_confirmation();
                    outcome = FailureOutcome::classify(&self.native, query, confirmed);
                    if public {
                        recovered = confirmed;
                    }
                }
            } else if let Command::Prepare(prepare, _) = &self.command
                && prepare.received_server_err()
            {
                outcome = FailureOutcome::ServerErr;
            }
        }
        *self.reply = Some(Reply {
            permit: Permit {
                lease: Some(self.lease),
                cleanup: Some(self.slots),
                settling: self.settling,
            },
            command: self.command,
            budget: self.budget,
            result,
            skipped: requested - self.skip,
            recovered,
            outcome,
            codec,
        });
        self.reply
    }
    async fn exchange(
        &mut self,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
        codec: &mut Option<OutputCodec>,
    ) -> Result<Delivered, QueryError> {
        if self.flush || matches!(self.command, Command::Prepare(..)) {
            while self.lease.release_async(&mut self.budget).await?.is_some() {}
        }
        if let Command::Prepare(prepare, _) = &mut self.command {
            let result = self.lease.prepare_async(prepare, &mut self.budget).await;
            if result.is_err()
                && prepare.received_server_err()
                && let Some(id) = prepare.statement_id()
            {
                let _recorded_or_retired = self.native.defer_statement(id);
            }
            return result.map(Delivered::Prepared);
        }
        let mut data = None;
        if let Some(input) = self.input.take() {
            let source = match input {
                crate::local::Input::File(path) => {
                    Source::open_async(path, &mut self.budget, gate, cancel).await?
                }
                crate::local::Input::Data(bytes) => {
                    let source = Source::memory(&bytes);
                    data = Some(bytes);
                    source
                }
            };
            let Command::Upload(slot) = &mut self.command else {
                return Err(malformed());
            };
            self.command = Command::Sql(
                slot.take()
                    .ok_or_else(malformed)?
                    .with_local_infile(source)?,
                false,
            );
        }
        let (query, stream, managed, public) = self.command.query().ok_or_else(malformed)?;
        if !public {
            *codec = self.native.lock_facts()?.metadata_codec();
        }
        let event = if self.skip != 0 && public && stream {
            match self
                .lease
                .skip_async(query, &mut self.budget, gate, &mut self.skip)
                .await?
            {
                Some(event) => Event::Stream(event),
                None => return Ok(Delivered::Skipped),
            }
        } else {
            match (stream, managed) {
                (false, false) => Event::Buffered(
                    self.lease
                        .query_async(
                            query,
                            &mut self.budget,
                            gate,
                            data.as_deref().unwrap_or_default(),
                        )
                        .await?,
                ),
                (true, false) => Event::Stream(
                    self.lease
                        .stream_async(
                            query,
                            &mut self.budget,
                            gate,
                            if public { self.rows } else { NonZeroUsize::MIN },
                        )
                        .await?,
                ),
                (false, true) => match self
                    .lease
                    .managed_async(query, &mut self.budget, gate)
                    .await?
                {
                    Managed::Public(response) => Event::Buffered(response),
                    Managed::InternalOutput { completion, .. } => {
                        publish(&self.native, self.limit, &completion)?;
                        Event::Output(completion.status_flags())
                    }
                },
                (true, true) => match self
                    .lease
                    .managed_stream_async(query, &mut self.budget, gate, self.rows)
                    .await?
                {
                    Managed::Public(event) => Event::Stream(event),
                    Managed::InternalOutput { completion, .. } => {
                        publish(&self.native, self.limit, &completion)?;
                        Event::Output(completion.status_flags())
                    }
                },
            }
        };
        match &event {
            Event::Buffered(response) => publish(&self.native, self.limit, response.completion())?,
            Event::Stream(StreamEvent::End { completion, .. }) => {
                publish(&self.native, self.limit, completion)?
            }
            _ => (),
        }
        Ok(Delivered::Event(event))
    }
}

// Busy scope exit closes the public cursor immediately. The active driver
// remains responsible for its own result and retires at its safe boundary.
#[derive(Default)]
struct Suspended {
    state: Mutex<Option<Live>>,
}

// The owner protects both unread responses and the gap before private SELECT.
// The measured user interval is excluded once, on the next public entry.
struct Live {
    owner: Option<Arc<OwnedCommand>>,
    command: Option<Command>,
    budget: Option<IoBudget>,
    returned: Option<Instant>,
    rows: Option<StreamRows>,
    options: Options,
    first: Option<CommandConfirmation>,
    recorded: bool,
    charset: Option<&'static str>,
    slots: Arc<AtomicBool>,
    prefix: ConfirmedPrefix,
    source: std::ops::Range<usize>,
    index: usize,
    total: u128,
    displaying: bool,
    receiving_rows: bool,
    boundary: bool,
    staged: Option<(StreamEvent, Option<OutputCodec>)>,
}
impl Live {
    // Rows and staged metadata alone cannot keep other commands off the wire.
    fn can_suspend(&self) -> bool {
        if !self.slots.load(SeqCst) {
            return self.owner.is_some() || self.rows.is_some() || self.staged.is_some();
        }
        let Some(Command::Call(flow)) = &self.command else {
            return false;
        };
        self.owner.is_some() && (flow.has_unread_response() || flow.awaiting_split_output())
    }

    // A set can contribute to the batch long before the enclosing request
    // completes. Only a complete request advances the confirmed source range.
    fn confirm(
        &mut self,
        py: Python<'_>,
        collected: &mut Collected,
        source: std::ops::Range<usize>,
        confirmation: CommandConfirmation,
        final_request: bool,
        complete: bool,
    ) -> PyResult<()> {
        let first = if let Some(first) = self.first {
            first
        } else {
            collected.first_confirmation(py, confirmation, final_request)?;
            self.total = collected.total;
            self.first = Some(confirmation);
            confirmation
        };
        if complete && !self.recorded {
            collected
                .prefix
                .record_confirmation(source, first)
                .map_err(|e| errors::wire(py, e))?;
            self.recorded = true;
        }
        Ok(())
    }
}
enum Action {
    Execute,
    Read(Option<usize>, bool),
    Scroll(usize),
    Next,
    Close,
    Local(Py<PyAny>),
}
enum Plan {
    Sql(binding::Request),
    Call(binding::call::NativeCall),
}
impl Plan {
    fn request(&mut self) -> &mut binding::Request {
        match self {
            Self::Sql(r) => r,
            Self::Call(c) => &mut c.call,
        }
    }
}
struct CommandArgs {
    sql: Py<PyString>,
    root: Option<Py<PyAny>>,
    kind: CommandKind,
}

enum CommandKind {
    Sql {
        many: bool,
        itemize: bool,
    },
    Call {
        database: Option<Py<PyAny>>,
        modes: binding::call::FrozenModes,
    },
}

impl CommandArgs {
    fn parse(method: &str, args: &Bound<'_, PyTuple>, core: &Core) -> PyResult<Self> {
        let sql = args.get_item(0)?;
        let present = |index| -> PyResult<Option<Bound<'_, PyAny>>> {
            if args.get_item(index)?.is_truthy()? {
                Ok(Some(args.get_item(index + 1)?))
            } else {
                Ok(None)
            }
        };
        let root = present(1)?;
        let kind = if method == "callproc" {
            let database = args.get_item(3)?;
            let modes = binding::call::FrozenModes::validate(
                &sql,
                root.as_ref(),
                Some(&database),
                Some(&args.get_item(4)?),
                core.prepared,
                core.connection.get().types.get(),
            )?;
            CommandKind::Call {
                database: (!database.is_none()).then(|| database.unbind()),
                modes,
            }
        } else {
            let source = (method == "load_local")
                .then(|| args.get_item(3))
                .transpose()?;
            binding::validate_sql(&sql, source.as_ref(), root.as_ref())?;
            let (many, itemize) = if source.is_some() {
                (false, true)
            } else {
                binding::flags(present(3)?.as_ref(), present(5)?.as_ref())?
            };
            CommandKind::Sql { many, itemize }
        };
        Ok(Self {
            sql: sql.cast_into::<PyString>()?.unbind(),
            root: root.map(Bound::unbind),
            kind,
        })
    }
}

#[pyclass(module = "sqlaero._sqlaero")]
struct Driver {
    core: Arc<Core>,
    saved: Arc<Suspended>,
    live: Option<Live>,
    active: bool,
    stage: &'static str,
    action: Action,
    permit: Option<Permit>,
    plan: Option<Plan>,
    pending: Option<binding::Continuation>,
    input: Option<crate::local::Input>,
    collected: Collected,
    credit: Option<sqlaero_core::memory::Reservation>,
    final_plan: Option<binding::Continuation>,
    snapshot: Option<Py<OutputTypes>>,
    sent: Arc<AtomicBool>,
    begun: bool,
    terminal: bool,
    published: bool,
    index: usize,
    source: std::ops::Range<usize>,
    flush: bool,
    waiting: Option<Arc<AtomicBool>>,
    primary: Option<(Py<PyAny>, Failure)>,
    transferred_call: Option<(Failure, Arc<crate::call::Output>)>,
    args: Option<CommandArgs>,
    call_output: Option<Arc<crate::call::Output>>,
}
impl Drop for Driver {
    fn drop(&mut self) {
        self.finish();
    }
}
impl Driver {
    fn new(
        py: Python<'_>,
        core: Arc<Core>,
        saved: Arc<Suspended>,
        method: &str,
        args: &Bound<'_, PyTuple>,
    ) -> PyResult<Self> {
        let stage = match method {
            "execute" => "cursor.execute",
            "executemany" => "cursor.executemany",
            "load_local" => "cursor.load_local",
            "callproc" => "cursor.callproc",
            "fetchone" => "cursor.fetchone",
            "fetchmany" => "cursor.fetchmany",
            "fetchall" => "cursor.fetchall",
            "scroll" => "cursor.scroll",
            "nextset" => "cursor.nextset",
            "close" => "cursor.close",
            "__anext__" => "cursor.__anext__",
            _ => return Err(invalid(py)),
        };
        let at_stage = |error| errors::at(py, error, stage);
        let command = matches!(
            method,
            "execute" | "executemany" | "callproc" | "load_local"
        )
        .then(|| CommandArgs::parse(method, args, &core))
        .transpose()
        .map_err(at_stage)?;
        let read = read_plan(py, &core.reader, method, args).map_err(at_stage)?;
        core.connection.get().check(py).map_err(at_stage)?;
        core.reader.begin_operation(py).map_err(at_stage)?;
        if core.retire_requested.load(SeqCst) {
            core.retire();
        }
        let mut driver = Self {
            core,
            saved,
            live: None,
            active: true,
            stage,
            action: Action::Close,
            permit: None,
            plan: None,
            pending: None,
            input: None,
            collected: Collected::default(),
            credit: None,
            final_plan: None,
            snapshot: None,
            sent: Arc::default(),
            begun: false,
            terminal: false,
            published: false,
            index: 0,
            source: 0..0,
            flush: false,
            waiting: None,
            primary: None,
            transferred_call: None,
            args: command,
            call_output: None,
        };
        if let Err(error) = driver.begin(py, method, args, read) {
            if driver
                .live
                .as_ref()
                .is_some_and(|live| live.slots.load(SeqCst))
            {
                return Err(driver.failure(py, error));
            }
            return Err(errors::at(py, error, driver.stage));
        }
        Ok(driver)
    }
    fn begin(
        &mut self,
        py: Python<'_>,
        method: &str,
        args: &Bound<'_, PyTuple>,
        read: ReadPlan,
    ) -> PyResult<()> {
        let core = &self.core;
        let conn = core.connection.get();
        if method == "close" && core.closed() {
            self.action = Action::Local(py.None());
            return Ok(());
        }
        let reader = &core.reader;
        if let Some(command) = &self.args {
            let budget = conn.runtime(py)?.timeouts.operation();
            core.validate_command(
                py,
                command.root.as_ref().map(|value| value.bind(py)),
                method == "load_local",
                &budget,
                || conn.check_entry(py),
            )?;
            if method == "load_local" {
                self.stage = crate::local::PREPARATION;
                self.input = Some(crate::local::Input::resolve(
                    py,
                    &args.get_item(3)?,
                    &budget,
                )?);
                conn.check_entry(py)?;
                core.observe(py)?;
                self.stage = "cursor.load_local";
            }
            let options = core.settings(py)?.options;
            self.snapshot = reader.format.preflight(py, options, conn.output_types())?;
            core.check_open(py)?;
            crate::control::checkpoint(py, Some(&budget))?;
            self.permit = Some(Permit::acquire(py, conn, None)?);
            self.action = Action::Execute;
            self.live = Some(Live {
                owner: None,
                command: None,
                budget: Some(budget),
                returned: None,
                rows: None,
                options,
                first: None,
                recorded: false,
                slots: Arc::default(),
                charset: None,
                prefix: ConfirmedPrefix::default(),
                source: 0..0,
                index: 0,
                displaying: false,
                receiving_rows: false,
                total: 0,
                boundary: false,
                staged: None,
            });
            self.flush = true;
            self.prepare(py)?;
            return Ok(());
        }
        reader.open(py)?;
        self.live = self
            .saved
            .state
            .lock()
            .map_err(|poison| {
                drop(poison);
                self.core.connection.get().retire();
                invalid(py)
            })?
            .take();
        if let Some(live) = &mut self.live {
            self.collected.prefix = std::mem::take(&mut live.prefix);
            self.collected.total = live.total;
            self.collected.final_first_known = live.first.is_some();
            self.source = live.source.clone();
            self.index = live.index;
            self.published = true;
        }
        if let Some(live) = &mut self.live
            && let Some(returned) = live.returned.take()
            && let Some(budget) = &mut live.budget
        {
            budget
                .exclude_idle(returned.elapsed())
                .map_err(|e| errors::timeout(py, e))?;
        }
        if method == "close"
            && !args.is_empty()
            && let Some(budget) = self.live.as_mut().and_then(|live| live.budget.as_mut())
        {
            args.get_item(0)?
                .cast::<crate::async_transaction::Transaction>()?
                .get()
                .cap(py, budget)?;
        }
        self.action = match method {
            "close" => {
                if core.streaming && (conn.native.is_closed() || conn.scheduled.load(SeqCst)) {
                    if self.live.as_ref().is_some_and(|s| s.owner.is_some()) {
                        conn.retire();
                    }
                    self.live = None;
                }
                Action::Close
            }
            "nextset" => {
                if !core.results(py)?.started {
                    return Err(errors::client(
                        py,
                        ClientErrorCode::SessionState,
                        "Cursor has no result sequence",
                    ));
                }
                if core.publish_next(py)? {
                    Action::Local(crate::py_util::bool_obj(py, true)?.into_any().unbind())
                } else {
                    core.check_stream_failure(py)?;
                    Action::Next
                }
            }
            "scroll" => {
                let value = args.get_item(0)?;
                let ReadPlan::Scroll(absolute) = read else {
                    return Err(invalid(py));
                };
                if core.streaming {
                    let offset = reader.scroll_offset(py, &value, "scroll target out of range")?;
                    let current = reader.position(py)?;
                    let target = if absolute {
                        Some(offset)
                    } else {
                        offset.checked_add(current as i128)
                    }
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| {
                        crate::errors::builtin_message::<pyo3::exceptions::PyIndexError>(
                            py,
                            "scroll target out of range",
                        )
                    })?;
                    let delta = target.checked_sub(current).ok_or_else(|| {
                        errors::client(
                            py,
                            ClientErrorCode::UnsupportedCapability,
                            "Streaming cursors support forward navigation only",
                        )
                    })?;
                    Action::Scroll(delta)
                } else {
                    reader.scroll_owned(py, &value, absolute)?;
                    Action::Local(py.None())
                }
            }
            _ => {
                let ReadPlan::Fetch(count, one) = read else {
                    return Err(invalid(py));
                };
                Action::Read(count, one)
            }
        };
        Ok(())
    }
    fn prepare(&mut self, py: Python<'_>) -> PyResult<()> {
        let core = &self.core;
        let conn = core.connection.get();
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        let budget = live.budget.as_ref().ok_or_else(|| invalid(py))?;
        let validate = || {
            core.reader.open(py)?;
            conn.open(py)
        };
        let control = crate::control::Control::new(budget, &validate);
        let refresh = {
            let facts = conn.facts(py)?;
            facts.needs_context() || core.prepared && facts.database.is_none()
        };
        if refresh {
            let bytes = if core.prepared {
                let mut bytes = Vec::new();
                sqlaero_core::bind::writer::append(
                    &mut bytes,
                    sqlaero_core::session::initialize::CONFIRM_FACTS_SQL,
                    conn.max_send,
                )
                .map_err(|e| errors::wire(py, e))?;
                bytes
            } else {
                connection::context_request(py, conn.max_send)?
            };
            live.command = Some(Command::Refresh(conn.query(py, bytes, false)?));
            return Ok(());
        }
        let (context, ansi, _) = conn.context(py)?;
        let types = conn.types.get();
        let mode = if core.prepared {
            binding::PlanMode::PreparedNative
        } else {
            binding::PlanMode::Text
        };
        let mut planner = if let Some(pending) = self.pending.take() {
            pending.resume(py, types, &control)?
        } else {
            let values = self.args.take().ok_or_else(|| invalid(py))?;
            let sql = values.sql.bind(py);
            let args = values.root.as_ref().map(|value| value.bind(py));
            match values.kind {
                CommandKind::Call { database, modes } => {
                    let prefix =
                        if core.prepared || matches!(modes, binding::call::FrozenModes::AllIn) {
                            ""
                        } else {
                            crate::call::slot_prefix(py, conn)?
                        };
                    let plan = binding::call::NativeCall::new(
                        sql,
                        args,
                        database.as_ref().map(|value| value.bind(py)),
                        modes,
                        prefix,
                        mode,
                        types,
                        &context,
                        ansi,
                        &control,
                    )?;
                    self.plan = Some(Plan::Call(plan));
                    return self.issue(py);
                }
                CommandKind::Sql { many, itemize } => {
                    binding::Planner::new(sql, args, many, itemize, mode, types, &control)?
                }
            }
        };
        if self.input.is_some() && planner.is_batch() {
            return Err(errors::client(
                py,
                ClientErrorCode::UnsupportedCapability,
                "load_local requires a single request",
            ));
        }
        let lease = self
            .permit
            .as_mut()
            .and_then(|p| p.lease.as_mut())
            .ok_or_else(|| invalid(py))?;
        let mut request = lease
            .with_cache(|cache| planner.next_cached(py, Some((conn, cache)), &context, &control))
            .map_err(|e| errors::query(py, e))??
            .ok_or_else(|| invalid(py))?;
        if !request.final_request {
            self.pending = Some(planner.suspend()?);
        } else if core.prepared {
            self.final_plan = Some(planner.suspend()?);
        } else {
            lease
                .with_cache(|cache| planner.publish(py, conn, cache, &context, true))
                .map_err(|e| errors::query(py, e))??;
        }
        if !core.prepared {
            let (bytes, local) =
                crate::local::statement(py, request.bytes, &context, ansi, budget)?;
            request.bytes = bytes;
            crate::local::authorize(py, local, self.input.is_some(), request.final_request)?;
        }
        self.plan = Some(Plan::Sql(request));
        self.issue(py)
    }
    fn statement(
        &mut self,
        py: Python<'_>,
        template: &binding::PreparedTemplate,
        handle: Option<sqlaero_core::protocol::prepared::Statement>,
    ) -> PyResult<Option<u32>> {
        let conn = self.core.connection.get();
        let context = conn.context(py)?.0;
        let capacity = conn.statement_cache_size;
        let source = self
            .final_plan
            .as_ref()
            .or(self.pending.as_ref())
            .and_then(binding::Continuation::source)
            .unwrap_or(&template.request[1..]);
        let lease = self
            .permit
            .as_mut()
            .and_then(|p| p.lease.as_mut())
            .ok_or_else(|| invalid(py))?;
        let facts = conn.facts(py)?;
        let key = sqlaero_core::session::cache::Key::new(source, &context, &facts, capacity);
        let id = lease.with_cache(|cache| {
            if let Some(handle) = handle {
                if let Some(key) = key {
                    cache.install(key, capacity, handle, template.request.clone());
                }
                Some(handle.id)
            } else {
                key.and_then(|key| cache.resolve(&key, &template.request, template.parameters))
            }
        });
        drop(facts);
        let id = id.map_err(|e| errors::query(py, e))?;
        if id.is_some() {
            self.publish_plan(py, true)?;
        }
        Ok(id)
    }
    fn publish_plan(&mut self, py: Python<'_>, success: bool) -> PyResult<()> {
        let Some(plan) = self.final_plan.take() else {
            return Ok(());
        };
        let conn = self.core.connection.get();
        let context = conn.context(py)?.0;
        let budget = self
            .live
            .as_ref()
            .and_then(|l| l.budget.as_ref())
            .ok_or_else(|| invalid(py))?;
        let validate = || conn.open(py);
        let mut planner = plan.resume(
            py,
            conn.types.get(),
            &crate::control::Control::new(budget, &validate),
        )?;
        let lease = self
            .permit
            .as_mut()
            .and_then(|p| p.lease.as_mut())
            .ok_or_else(|| invalid(py))?;
        lease
            .with_cache(|cache| planner.publish(py, conn, cache, &context, success))
            .map_err(|e| errors::query(py, e))?
    }
    fn issue(&mut self, py: Python<'_>) -> PyResult<()> {
        let mut plan = self.plan.take().ok_or_else(|| invalid(py))?;
        if let Some(template) = plan.request().prepared.take() {
            if let Some(id) = self.statement(py, &template, None)? {
                plan.request()
                    .bytes
                    .get_mut(1..5)
                    .ok_or_else(|| invalid(py))?
                    .copy_from_slice(&id.to_le_bytes());
            } else {
                plan.request().prepared = Some(template);
            }
        }
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        let conn = self.core.connection.get();
        live.first = None;
        live.recorded = false;
        self.index = 0;
        self.source = plan.request().source_rows.clone();
        if let Some(template) = plan.request().prepared.take() {
            let prepare = Prepare::new(
                Arc::clone(&template.request),
                conn.capabilities,
                conn.max_send,
                conn.max_receive,
                conn.result_limit,
                conn.native.result_pool.clone(),
            )
            .map_err(|e| errors::query(py, e))?;
            live.command = Some(Command::Prepare(prepare, template));
            self.plan = Some(plan);
            return Ok(());
        }
        live.command = Some(match plan {
            Plan::Sql(request) => {
                let q = conn.query(py, request.bytes, false)?;
                if self.input.is_some() {
                    Command::Upload(Some(q))
                } else if self.core.streaming && request.final_request {
                    Command::Sql(q.with_streaming().map_err(|e| errors::query(py, e))?, true)
                } else {
                    Command::Sql(q, false)
                }
            }
            Plan::Call(plan) => {
                let pool = conn.native.result_pool.clone();
                let output = crate::call::Output::new(
                    py,
                    &plan.output_positions,
                    live.options,
                    pool.clone(),
                    conn.result_limit,
                )?;
                let scope = sqlaero_core::memory::Scope::new(pool, conn.result_limit)
                    .map_err(|e| output::memory(py, e))?;
                let policy = Policy {
                    multi_statements: !self.core.prepared && !plan.output_positions.is_empty() && {
                        let enabled = conn.facts(py)?.multi_statements;
                        enabled.ok_or_else(|| {
                            errors::client(
                                py,
                                ClientErrorCode::SessionState,
                                "CALL requires a confirmed multi_statements policy",
                            )
                        })?
                    },
                    streaming: self.core.streaming,
                    send_limit: conn.max_send,
                };
                let flow = Flow::build(
                    py,
                    conn,
                    plan,
                    output.clone(),
                    policy,
                    &scope,
                    live.budget.as_ref().ok_or_else(|| invalid(py))?,
                    |bytes| conn.query(py, bytes, false),
                )?;
                self.call_output = Some(output);
                Command::Call(flow)
            }
        });
        Ok(())
    }
}

impl Driver {
    fn can_suspend(&self) -> bool {
        self.waiting.is_none()
            && self.primary.is_none()
            && !self.core.closed()
            && !self.core.retire_requested.load(SeqCst)
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.budget.is_some() && live.can_suspend())
    }

    fn failure(&mut self, py: Python<'_>, error: PyErr) -> PyErr {
        let error = if let Some((primary, failure)) = self.primary.take() {
            let primary = PyErr::from_value(primary.into_bound(py));
            self.terminal = true;
            self.core.connection.get().retire();
            let primary =
                errors::additional_checked(py, &primary, error, "cursor.callproc.clear_slots")
                    .err()
                    .unwrap_or(primary);
            failure.note(py, &primary, false);
            primary
        } else {
            // Only an already published, resumable stream can retain dirty
            // slots after an error. Retire before settling any other permit.
            let resumable = self.published
                && !self.terminal
                && self.stage != "cursor.close"
                && self.can_suspend();
            if let Some(live) = &mut self.live
                && live.slots.load(SeqCst)
                && (!resumable
                    || live
                        .budget
                        .as_ref()
                        .is_some_and(|budget| budget.check().is_err()))
            {
                self.terminal = true;
                self.core.connection.get().retire();
                let pending = match &mut live.command {
                    Some(Command::Call(flow)) => Some(flow.pending_cleanup()),
                    _ => self.transferred_call.take(),
                };
                if let Some((failure, output)) = pending {
                    output.fail();
                    failure.note(py, &error, false);
                }
            }
            error
        };
        if self.waiting.is_none()
            && let Some(mut permit) = self.permit.take()
        {
            match permit.finish(py) {
                Ok(owner) => {
                    if let Some(live) = &mut self.live {
                        live.owner = owner;
                    }
                }
                Err(_) => self.terminal = true,
            }
        }
        let mut error = errors::at(py, error, self.stage);
        if self.stage == "cursor.close" {
            self.core.retire();
        }
        if self.terminal || self.begun && !self.published {
            errors::note_format(py, &error, format_args!("{}", self.collected.prefix));
            let recorded = self.live.as_ref().is_some_and(|live| live.recorded);
            let request = self
                .collected
                .prefix
                .commands
                .saturating_sub(usize::from(recorded));
            errors::note_format(
                py,
                &error,
                format_args!(
                    "while processing request {request}, result set {}; source rows {}..{}; no request was replayed",
                    self.index, self.source.start, self.source.end
                ),
            );
            if self.begun
                && !self.published
                && let Err(secondary) = self.publish(py, true)
                && let Err(failure) =
                    errors::additional_checked(py, &error, secondary, "cursor.publish_prefix")
            {
                error = failure;
            }
            let snapshot = errors::SavedFailure::capture(py, &error).ok().map(Arc::new);
            if let Ok(mut state) = self.core.results(py)
                && !self.core.closed()
            {
                state.failed = true;
                state.started = true;
                let previous = std::mem::replace(&mut state.failure_note, snapshot);
                drop(state);
                drop(previous);
            }
            if let Some(live) = &mut self.live {
                live.command = None;
                live.owner = None;
            }
        }
        error
    }
    fn handoff(&mut self, py: Python<'_>) -> PyResult<()> {
        if !self.begun && self.sent.load(SeqCst) {
            self.core.handoff(py, &mut self.begun, &mut self.snapshot)?;
            let old = self
                .saved
                .state
                .lock()
                .map_err(|poison| {
                    drop(poison);
                    self.core.connection.get().retire();
                    invalid(py)
                })?
                .take();
            drop(old);
        }
        Ok(())
    }
    fn submit(&mut self, py: Python<'_>, limit: usize) -> PyResult<Py<PyAny>> {
        let conn = self.core.connection.get();
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        crate::control::checkpoint(py, Some(live.budget.as_ref().ok_or_else(|| invalid(py))?))?;
        let discard = matches!(self.action, Action::Close)
            || matches!(self.action, Action::Next) && !live.boundary;
        if discard && live.receiving_rows {
            if let Some(rows) = &mut live.rows {
                rows.discard();
            }
            match &mut live.command {
                Some(Command::Sql(query, true))
                    if query.at_stream_boundary() || query.resource_paused() =>
                {
                    query
                        .discard_current_rows()
                        .map_err(|e| errors::query(py, e))?
                }
                Some(Command::Call(flow)) if flow.at_stream_boundary() => {
                    flow.discard_current_rows(py)?
                }
                _ => (),
            }
        } else if let Some(rows) = &mut live.rows
            && !rows.is_complete()
            && !(matches!(self.action, Action::Read(..))
                && live
                    .command
                    .as_ref()
                    .is_some_and(Command::has_deferred_pause))
            && let Err(memory) = rows.reserve_batch()
        {
            if matches!(memory, sqlaero_core::memory::MemoryError::Result { .. })
                && rows.available() == 0
                && !rows.has_live_charges()
            {
                self.terminal = true;
                conn.retire();
            }
            return Err(output::memory(py, &memory));
        }
        let mut permit = match self.permit.take() {
            Some(permit) => permit,
            None => Permit::acquire(py, conn, live.owner.as_ref())?,
        };
        if live.slots.load(SeqCst)
            && let Some(Command::Call(flow)) = &mut live.command
        {
            self.transferred_call = Some(flow.pending_cleanup());
        }
        let mut lease = permit.lease.take().ok_or_else(|| invalid(py))?;
        let budget = live.budget.take().ok_or_else(|| invalid(py))?;
        let slot = lease.slot();
        let command = live.command.take().ok_or_else(|| invalid(py))?;
        if !self.begun
            && !self.published
            && matches!(
                command,
                Command::Sql(..) | Command::Upload(_) | Command::Call(_)
            )
        {
            lease
                .observe_target(self.sent.clone())
                .map_err(|e| errors::query(py, e))?;
        }
        if matches!(command, Command::Call(_)) {
            lease
                .guard_cleanup(live.slots.clone())
                .map_err(|e| errors::query(py, e))?;
        }
        let input = if matches!(command, Command::Upload(_)) {
            // Keep the resolved path for diagnostics without repeating __fspath__.
            if let Some(crate::local::Input::File(path)) = &self.input {
                let mut owned = std::path::PathBuf::new();
                owned
                    .try_reserve_exact(path.as_os_str().len())
                    .map_err(|_| errors::memory_error(py))?;
                owned.push(path);
                Some(crate::local::Input::File(owned))
            } else {
                self.input.take()
            }
        } else {
            None
        };
        let work = Work {
            reply: crate::py_util::boxed(py, None)?,
            native: conn.native.clone(),
            lease,
            settling: permit.settling.clone(),
            command,
            budget,
            limit: conn.max_send,
            slots: live.slots.clone(),
            skip: if let Action::Scroll(n) = self.action {
                n
            } else {
                0
            },
            rows: NonZeroUsize::new(limit).unwrap_or(NonZeroUsize::MIN),
            flush: std::mem::take(&mut self.flush),
            input,
        };
        self.waiting = Some(permit.settling.clone());
        Ok(crate::py_util::py_new(
            py,
            Operation::session(
                conn.owner.clone_ref(py),
                Job::Cursor(crate::py_util::boxed(py, work)?),
                Some(slot),
                permit.settling.clone(),
            ),
        )?
        .into_any())
    }
    fn accept(&mut self, py: Python<'_>, reply: Reply) -> PyResult<()> {
        let Reply {
            permit,
            mut command,
            budget,
            result,
            skipped,
            recovered,
            outcome,
            codec,
        } = reply;
        if !self
            .waiting
            .as_ref()
            .is_some_and(|expected| Arc::ptr_eq(expected, &permit.settling))
        {
            return Err(invalid(py));
        }
        self.permit = Some(permit);
        self.waiting = None;
        self.credit = None;
        if let Command::Call(flow) = &mut command
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.slots.load(SeqCst))
        {
            self.transferred_call = Some(flow.pending_cleanup());
        }
        self.handoff(py)?;
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        live.budget = Some(budget);
        let conn = self.core.connection.get();
        if let Action::Scroll(remaining) = &mut self.action
            && skipped > 0
        {
            *remaining -= skipped;
            let rows = live.rows.as_mut().ok_or_else(|| invalid(py))?;
            rows.advance_unbuffered(py, skipped)?;
            self.core.reader.sync_stream_position(py, rows)?;
        }
        let result = match result {
            Ok(result) => result,
            Err(QueryError::Paused(memory)) => {
                let error = output::memory(py, &memory);
                let deferred = command
                    .query()
                    .is_some_and(|(query, ..)| query.pause_was_deferred());
                if !deferred
                    && matches!(memory, sqlaero_core::memory::MemoryError::Result { .. })
                    && live
                        .rows
                        .as_ref()
                        .is_none_or(|r| r.available() == 0 && !r.has_live_charges())
                {
                    conn.retire();
                    self.terminal = true;
                    errors::note(
                        py,
                        &error,
                        "The minimum current row cannot fit the result memory limit. The incomplete connection was retired.",
                    );
                } else {
                    live.command = Some(command);
                    errors::note(py, &error, RETAINED_PREFIX);
                }
                return Err(error);
            }
            Err(e) if matches!(command, Command::Prepare(..)) => {
                let handles = self
                    .permit
                    .as_mut()
                    .and_then(|p| p.lease.as_mut())
                    .and_then(|lease| lease.with_cache(|cache| cache.handles()).ok());
                let error =
                    crate::statement::prepare_error(py, e, handles, conn.statement_cache_size);
                let _ = self.publish_plan(py, false);
                return Err(crate::statement::prepare_failure(py, error));
            }
            Err(e) => {
                let error = errors::query_with_codec(py, &e, codec);
                if matches!(command, Command::Upload(_))
                    && matches!(e, QueryError::Local(LocalError::Source(_)))
                    && let Some(crate::local::Input::File(path)) = &self.input
                {
                    crate::local::preparation_note(py, &error, path);
                    errors::note_format(
                        py,
                        &error,
                        format_args!(
                            "while executing with authorized source=file {}; no file contents are included in this diagnostic",
                            crate::preview::path(path.to_str().unwrap_or("<non-Unicode path>"))
                        ),
                    );
                    self.stage = crate::local::PREPARATION;
                }
                if let Some((query, ..)) = command.query() {
                    crate::local::failure(py, query, &error);
                }
                errors::note(py, &error, outcome.diagnostic());
                self.terminal = self.begun || self.published;
                if let Some(ack) = recovered
                    && matches!(command, Command::Sql(..))
                {
                    if let Err(secondary) = live.confirm(
                        py,
                        &mut self.collected,
                        self.source.clone(),
                        ack,
                        self.pending.is_none(),
                        true,
                    ) {
                        errors::additional_checked(
                            py,
                            &error,
                            secondary,
                            "cursor.first_confirmation",
                        )?;
                    } else if self.published
                        && let Ok(mut state) = self.core.results(py)
                    {
                        state.batch = Some(live.total);
                    }
                }
                self.transferred_call = None;
                if let Command::Call(flow) = &mut command
                    && self.primary.is_none()
                    && let Some(failure) = flow.rescue(py, conn, &error)?
                {
                    live.command = Some(command);
                    self.primary = Some((error.into_value(py).into_any(), failure));
                    return Ok(());
                }
                return Err(error);
            }
        };
        // The next callback can cancel its Task before the new waiter attaches.
        // Keep exclusivity but stop attributing the previous write to that request.
        if matches!(command, Command::Prepare(..) | Command::Refresh(_))
            || (matches!(command, Command::Sql(..)) && command.finished() && self.pending.is_some())
        {
            self.permit
                .as_mut()
                .and_then(|permit| permit.lease.as_mut())
                .ok_or_else(|| invalid(py))?
                .stage_next_command()
                .map_err(|e| errors::query(py, e))?;
        }
        let mut event = match result {
            Delivered::Skipped => {
                live.command = Some(command);
                return Ok(());
            }
            Delivered::Prepared(handle) => {
                let Command::Prepare(_, template) = command else {
                    return Err(invalid(py));
                };
                if handle.parameters != template.parameters {
                    let _ = self.publish_plan(py, false);
                    return Err(crate::statement::prepare_failure(
                        py,
                        crate::statement::parameter_count(py, handle, template.parameters),
                    ));
                }
                let id = self
                    .statement(py, &template, Some(handle))?
                    .ok_or_else(|| invalid(py))?;
                let request = self.plan.as_mut().ok_or_else(|| invalid(py))?.request();
                request
                    .bytes
                    .get_mut(1..5)
                    .ok_or_else(|| invalid(py))?
                    .copy_from_slice(&id.to_le_bytes());
                return self.issue(py);
            }
            Delivered::Event(event) => Some(event),
        };
        match &mut command {
            Command::Refresh(_) => {
                let Some(Event::Buffered(Response::Rows(rows))) = event else {
                    return Err(invalid(py));
                };
                let mut facts = conn.facts(py)?;
                let confirmation = if self.core.prepared {
                    facts.confirm_initialization(&rows).map(|_| ())
                } else {
                    facts.confirm_context(&rows)
                };
                if let Err(error) = confirmation {
                    drop(facts);
                    return Err(errors::wire(py, error));
                }
                if facts.needs_context() || self.core.prepared && facts.database.is_none() {
                    drop(facts);
                    return Err(errors::client(
                        py,
                        ClientErrorCode::SessionState,
                        "The prepared statement schema or lexical context is unconfirmed",
                    ));
                }
                let context = facts.execution_context(conn.max_send);
                drop(facts);
                let context = context.map_err(|error| errors::context_error(py, error))?;
                conn.native
                    .remember_context(context)
                    .map_err(|e| errors::access(py, e))?;
                return self.prepare(py);
            }
            Command::Call(flow) => {
                event = match flow.accept_async(py, conn, event.take().ok_or_else(|| invalid(py))?)
                {
                    Ok(event) => event,
                    Err(error) => {
                        self.terminal = true;
                        self.transferred_call = None;
                        if self.primary.is_none()
                            && let Some(failure) = flow.rescue(py, conn, &error)?
                        {
                            live.command = Some(command);
                            self.primary = Some((error.into_value(py).into_any(), failure));
                            return Ok(());
                        }
                        return Err(error);
                    }
                };
            }
            _ => (),
        }
        let finished = command.finished();
        let confirmed = match &command {
            Command::Call(flow) => flow.call_completed(),
            _ => finished,
        };
        if !finished {
            live.command = Some(command);
        }
        self.transferred_call = None;
        let request_index = self.collected.prefix.commands;
        let confirmation = match &event {
            Some(Event::Buffered(response)) => Some(CommandConfirmation::from_response(response)),
            Some(Event::Stream(StreamEvent::End {
                completion,
                total_rows,
                ..
            })) => Some(CommandConfirmation::from_completion(
                completion,
                *total_rows,
            )),
            _ => None,
        };
        if let Some(confirmation) = confirmation {
            live.confirm(
                py,
                &mut self.collected,
                self.source.clone(),
                confirmation,
                self.pending.is_none(),
                confirmed,
            )?;
            if self.published {
                self.core.results(py)?.batch = Some(live.total);
            }
        }
        let Some(event) = event else {
            if finished && let Some((primary, failure)) = self.primary.take() {
                let error = PyErr::from_value(primary.into_bound(py));
                failure.note(py, &error, true);
                return Err(error);
            }
            return Ok(());
        };
        let codec = conn.facts(py)?.metadata_codec();
        match event {
            Event::Buffered(response) => {
                let names_codec = match codec {
                    Some(codec) => codec,
                    None if matches!(response, Response::Command(_)) => {
                        conn.auxiliary_context(py)?.metadata
                    }
                    None => {
                        return Err(errors::client(
                            py,
                            ClientErrorCode::UnsupportedCharset,
                            "The completed result has no confirmed metadata encoding",
                        ));
                    }
                };
                self.collected
                    .chain
                    .push(NativeSet {
                        response,
                        names_codec,
                        options: live.options,
                        request_index,
                        set_index: self.index,
                    })
                    .map_err(|e| output::memory(py, e))?;
                self.index += 1;
                if finished && self.pending.is_some() {
                    return self.prepare(py);
                }
            }
            Event::Stream(event) => {
                if matches!(event, StreamEvent::Header(_)) {
                    live.receiving_rows = true;
                    live.charset = crate::stream::results_charset(&*conn.facts(py)?);
                }
                if matches!(event, StreamEvent::End { .. }) {
                    live.receiving_rows = false;
                    self.index += 1;
                }
                if matches!(self.action, Action::Execute) && request_index > 0 {
                    live.staged = Some((event, codec));
                    return self.publish(py, true);
                }
                let change = if matches!(
                    event,
                    StreamEvent::End {
                        total_rows: Some(_),
                        ..
                    }
                ) {
                    let after = crate::stream::results_charset(&*conn.facts(py)?);
                    live.charset
                        .take()
                        .filter(|before| Some(*before) != after)
                        .map(|before| (before, after.unwrap_or("unconfirmed or unsupported")))
                } else {
                    None
                };
                if let Some((before, after)) = change {
                    // Do not expose the retained tail after an encoding change.
                    // Counts and metadata remain factual even on this boundary.
                    if live.displaying
                        && let StreamEvent::End {
                            completion,
                            total_rows,
                            ..
                        } = &event
                    {
                        *self.core.counters(py)? = Some(Counts::stream(completion, *total_rows));
                    }
                    self.terminal = true;
                    if !finished {
                        conn.retire();
                    }
                    return Err(crate::stream::charset_error(py, before, after, finished));
                }
                if let Err(error) = self.stream_event(py, event, codec) {
                    self.terminal = true;
                    return Err(error);
                }
            }
            Event::Output(_) => return Err(invalid(py)),
        }
        Ok(())
    }
    fn stream_event(
        &mut self,
        py: Python<'_>,
        event: StreamEvent,
        codec: Option<OutputCodec>,
    ) -> PyResult<()> {
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        let discard = matches!(self.action, Action::Close)
            || matches!(self.action, Action::Next) && !live.boundary;
        let core = &self.core;
        match event {
            StreamEvent::Header(header) => {
                live.boundary = false;
                live.displaying = !discard;
                if !discard {
                    live.rows = Some(core.reader.stream_header(
                        py,
                        header,
                        live.options,
                        codec.ok_or_else(|| {
                            errors::client(
                                py,
                                ClientErrorCode::UnsupportedCharset,
                                "The streaming result has no confirmed metadata encoding",
                            )
                        })?,
                    )?);
                    *core.counters(py)? = None;
                }
            }
            StreamEvent::Rows(batch) => {
                if !discard {
                    live.rows
                        .as_mut()
                        .ok_or_else(|| invalid(py))?
                        .push(batch)
                        .map_err(|e| output::memory(py, e))?;
                }
            }
            StreamEvent::End {
                tail,
                completion,
                total_rows,
                ..
            } => {
                if !discard || live.displaying {
                    *core.counters(py)? = Some(Counts::stream(&completion, total_rows));
                    if discard {
                        live.rows = None;
                    } else if let Some(rows) = &mut live.rows {
                        if let Some(tail) = tail {
                            rows.push(tail).map_err(|e| output::memory(py, e))?;
                        }
                        core.reader.finish_stream(
                            py,
                            rows,
                            total_rows.ok_or_else(|| invalid(py))?,
                        )?;
                    } else {
                        core.reader.clear_result(py)?;
                    }
                }
                live.boundary = true;
                live.displaying = false;
            }
        }
        if matches!(self.action, Action::Next) && !discard {
            self.action = Action::Local(crate::py_util::bool_obj(py, true)?.into_any().unbind());
        }
        if matches!(self.action, Action::Execute) {
            self.publish(py, true)?;
        }
        Ok(())
    }
    fn publish(&mut self, py: Python<'_>, stream: bool) -> PyResult<()> {
        let live = self.live.as_ref().ok_or_else(|| invalid(py))?;
        let batch = (!stream || self.collected.final_first_known).then_some(live.total);
        self.published = true;
        let publication = self
            .collected
            .chain
            .take_next()
            .map(|set| self.core.publish_set(py, set))
            .transpose();
        if publication.is_err() {
            self.terminal = true;
            self.collected.chain = Chain::default();
        }
        drop(self.core.replace_results(
            py,
            Results {
                started: true,
                batch,
                pending: std::mem::take(&mut self.collected.chain),
                call_output: self.call_output.take(),
                ..Results::default()
            },
        )?);
        publication?;
        self.action = Action::Local(output::optional_count(py, batch)?.unbind());
        Ok(())
    }
    fn advance(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if self.primary.is_some() {
            return self.submit(py, 1);
        }
        if matches!(self.action, Action::Close)
            && let Some(live) = &mut self.live
        {
            live.staged.take();
        }
        // A staged header still needs its rows from the wire. Do not abandon
        // the buffered batch prefix until that next set can be consumed.
        if matches!(self.action, Action::Next)
            && self
                .live
                .as_ref()
                .is_some_and(|live| matches!(live.staged, Some((StreamEvent::Header(_), _))))
        {
            self.core.connection.get().open(py)?;
        }
        if matches!(self.action, Action::Next)
            && let Some((event, codec)) = self.live.as_mut().and_then(|l| l.staged.take())
        {
            self.core.reader.end_set(py)?;
            if let Some(live) = &mut self.live {
                live.boundary = true;
            }
            if let Err(error) = self.stream_event(py, event, codec) {
                self.terminal = true;
                return Err(error);
            }
        }
        let core = &self.core;
        let reader = &core.reader;
        let pending = self.live.as_ref().is_some_and(|s| s.command.is_some());
        match &mut self.action {
            Action::Execute => {
                if pending {
                    return self.submit(py, 1);
                }
                self.publish(py, false)?;
                self.live = None;
                self.advance(py)
            }
            Action::Local(value) => Ok(value.clone_ref(py)),
            Action::Close => {
                if pending {
                    return self.submit(py, 1024);
                }
                core.retire();
                self.live = None;
                Ok(py.None())
            }
            Action::Next => {
                if pending && self.permit.is_none() {
                    let conn = core.connection.get();
                    conn.open(py)?;
                    let owner = self.live.as_ref().and_then(|live| live.owner.as_ref());
                    self.permit = Some(Permit::acquire(py, conn, owner)?);
                }
                reader.end_set(py)?;
                if let Some(live) = &mut self.live {
                    live.rows = None;
                }
                if pending {
                    return self.submit(py, 1);
                }
                self.live = None;
                Ok(py.None())
            }
            Action::Scroll(remaining) => {
                let Some(rows) = self.live.as_mut().and_then(|s| s.rows.as_mut()) else {
                    reader.forward_to(py, reader.position(py)?.saturating_add(*remaining))?;
                    return Ok(py.None());
                };
                if !rows.is_complete() && *remaining != 0 {
                    core.check_stream_failure(py)?;
                    core.connection.get().open(py)?;
                }
                *remaining -= reader.skip_stream_cached(py, rows, *remaining)?;
                if *remaining == 0 {
                    return Ok(py.None());
                }
                if rows.is_complete() {
                    return Err(crate::errors::builtin_message::<
                        pyo3::exceptions::PyIndexError,
                    >(py, "scroll target exceeds the result"));
                }
                let limit = (*remaining).min(1024);
                self.submit(py, limit)
            }
            Action::Read(count, one) => {
                let value = if let Some(live) = &mut self.live
                    && let Some(rows) = &mut live.rows
                {
                    let complete = rows.is_complete();
                    if !complete {
                        core.check_stream_failure(py)?;
                        core.connection.get().open(py)?;
                    }
                    let available = rows.available();
                    let columnar = reader.format.provider().is_some();
                    let enough = count.is_some_and(|n| available >= n);
                    if !rows.is_complete()
                        && (!enough || columnar && available == 1 && *count != Some(0))
                    {
                        // The reply returned ownership of the same Query. Its
                        // deferred refusal precedes both kinds of local credit.
                        if !enough
                            && live
                                .command
                                .as_ref()
                                .is_some_and(Command::has_deferred_pause)
                        {
                            return self.submit(py, 1);
                        }
                        let remaining = count.map_or(usize::MAX, |n| n.saturating_sub(available));
                        let limit = if !columnar {
                            let (limit, credit) = rows
                                .row_credit(remaining.min(1024), core.connection.get().compressed())
                                .map_err(|memory| {
                                    let error = output::memory(py, memory);
                                    errors::note(py, &error, RETAINED_PREFIX);
                                    error
                                })?;
                            self.credit = credit;
                            limit
                        } else if available == 0 {
                            1
                        } else {
                            match reader.prefix_credit(
                                py,
                                rows,
                                live.budget.as_ref().ok_or_else(|| invalid(py))?,
                                remaining,
                                core.connection.get().compressed(),
                            )? {
                                PrefixCredit::Batch(guard, n) => {
                                    self.credit = Some(guard);
                                    n
                                }
                                PrefixCredit::Single(guard) => {
                                    self.credit = Some(guard);
                                    1
                                }
                                PrefixCredit::Pause(error) => {
                                    return Err(output::memory(py, error));
                                }
                                PrefixCredit::Impossible(error) => {
                                    self.terminal = true;
                                    core.connection.get().retire();
                                    return Err(output::memory(py, error));
                                }
                            }
                        };
                        if !enough {
                            return self.submit(py, limit);
                        }
                        self.credit = None;
                    }
                    reader.stream_read(
                        py,
                        rows,
                        *count,
                        *one,
                        live.budget.as_ref().ok_or_else(|| invalid(py))?,
                        || {
                            if core.retire_requested.load(SeqCst) {
                                return Err(Reader::closed_error(py));
                            }
                            if !complete {
                                core.connection.get().open(py)?;
                            }
                            Ok(())
                        },
                    )?
                } else {
                    return read_buffered(py, reader, *count, *one, self.stage);
                };
                if self.stage == "cursor.__anext__" && value.is_none() {
                    return Err(PyStopAsyncIteration::new_err(()));
                }
                Ok(value.unbind())
            }
        }
    }
}
#[pymethods]
impl Driver {
    fn step(&mut self, py: Python<'_>, reply: Option<&Bound<'_, Received>>) -> PyResult<Py<PyAny>> {
        if !self.active || self.waiting.is_some() != reply.is_some() {
            return Err(invalid(py));
        }
        (|| {
            self.core.connection.get().check(py)?;
            if let Some(received) = reply {
                let reply = received
                    .try_borrow_mut()?
                    .reply
                    .take()
                    .ok_or_else(|| invalid(py))?;
                self.accept(py, reply)?;
                if let Some(live) = &self.live
                    && let Some(budget) = &live.budget
                {
                    crate::control::checkpoint(py, Some(budget))?;
                }
            }
            let value = self.advance(py)?;
            if self.waiting.is_none()
                && let Some(mut permit) = self.permit.take()
            {
                if let Some(live) = &mut self.live
                    && matches!(&live.command, Some(Command::Call(flow)) if flow.awaiting_split_output())
                {
                    permit.lease.as_mut().ok_or_else(|| invalid(py))?
                        .pause_between_commands().map_err(|e| errors::query(py, e))?;
                } else if permit.cleanup.as_ref().is_some_and(|slots| slots.load(SeqCst))
                    && !matches!(self.live.as_ref().and_then(|live| live.command.as_ref()),
                        Some(Command::Call(flow)) if flow.has_unread_response())
                {
                    self.core.connection.get().retire();
                    return Err(invalid(py));
                }
                let owner = permit.finish(py)?;
                if let Some(live) = &mut self.live {
                    live.owner = owner;
                }
            }
            Ok(value)
        })()
        .map_err(|error| {
            self.credit = None;
            self.failure(py, error)
        })
    }
    fn cancel(&mut self, py: Python<'_>) {
        if self.handoff(py).is_ok()
            && self.begun
            && !self.published
            && self.collected.prefix.commands > 0
        {
            let _ = self.publish(py, true);
        }
        // Dropping the last suspended response owner can retire the wire
        // after the bridge has already released its reply.
        self.finish();
        self.core.connection.get().cancel_closed();
    }
    fn finish(&mut self) {
        self.credit = None;
        if !std::mem::take(&mut self.active) {
            return;
        }
        let suspend = self.can_suspend();
        if self.primary.is_some()
            || !suspend
                && self
                    .live
                    .as_ref()
                    .is_some_and(|live| live.slots.load(SeqCst))
        {
            self.core.connection.get().retire();
            if let Some((_, output)) = self.transferred_call.take() {
                output.fail();
            }
        }
        self.permit = None;
        if let Some(mut live) = self.live.take()
            && suspend
        {
            live.prefix = std::mem::take(&mut self.collected.prefix);
            live.source = self.source.clone();
            live.index = self.index;
            live.returned = Some(Instant::now());
            let old = lock(&self.saved.state).replace(live);
            drop(old);
        }
        if self.core.retire_requested.load(SeqCst) {
            self.core.retire();
            let old = lock(&self.saved.state).take();
            drop(old);
        }
        self.core.reader.finish_operation();
        // Tracebacks can keep the finished driver alive after the caller catches an error.
        drop(self.pending.take());
        drop(self.final_plan.take());
    }
    fn __traverse__(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        if let Some(args) = &self.args {
            visit.call(&args.sql)?;
            visit.call(args.root.as_ref())?;
            if let CommandKind::Call { database, .. } = &args.kind {
                visit.call(database.as_ref())?;
            }
        }
        if let Some((primary, _)) = &self.primary {
            visit.call(primary)?;
        }
        visit.call(self.snapshot.as_ref())?;
        if let Some(plan) = &self.final_plan {
            plan.traverse(&visit)?;
        }
        if let Some(pending) = &self.pending {
            pending.traverse(&visit)?;
        }
        if let Action::Local(value) = &self.action {
            visit.call(value)?;
        }
        Ok(())
    }
    fn __clear__(&mut self) {
        self.finish();
        self.snapshot = None;
        self.args = None;
        self.primary = None;
    }
}

struct Parts<'a> {
    core: &'a Arc<Core>,
    live: &'a Arc<Suspended>,
}
impl Parts<'_> {
    fn check_loop(&self, py: Python<'_>) -> PyResult<()> {
        self.core.connection.get().check(py)
    }
    fn check_open(&self, py: Python<'_>) -> PyResult<()> {
        let _operation = self.core.reader.operation(py)?;
        self.core.check_open(py)
    }
    fn retire(&self, py: Python<'_>) {
        self.core.retire_requested.store(true, SeqCst);
        if let Ok(_operation) = self.core.reader.operation(py) {
            self.core.retire();
            let old = lock(&self.live.state).take();
            drop(old);
        }
    }
    fn abort(&self) {
        let connection = self.core.connection.get();
        connection.retire();
        connection.abandon(true);
        self.core.retire();
        let old = lock(&self.live.state).take();
        drop(old);
    }
    fn abort_cursor(&self) {
        let live = lock(&self.live.state).take();
        if self.core.streaming
            && live
                .as_ref()
                .is_some_and(|live| live.owner.is_some() || live.slots.load(SeqCst))
        {
            self.abort();
        } else {
            self.core.retire();
        }
        drop(live);
    }
}
pub(crate) fn revoke(cursor: &Bound<'_, PyAny>, cancelled: bool) -> PyResult<()> {
    let parts = parts(cursor)?;
    if cancelled {
        parts.abort();
    } else {
        parts.retire(cursor.py());
    }
    Ok(())
}
pub(crate) fn drain<'py>(
    cursor: &Bound<'py, PyAny>,
    scope: &Bound<'py, crate::async_transaction::Transaction>,
) -> PyResult<Bound<'py, PyAny>> {
    CursorFlow::start(cursor, "close", [scope.clone().into_any()], None)
}

#[pyfunction]
pub(crate) fn _cursor_local(
    py: Python<'_>,
    cursor: &Bound<'_, PyAny>,
    method: &str,
    args: &Bound<'_, PyTuple>,
) -> PyResult<Py<PyAny>> {
    let parts = parts(cursor)?;
    let core = parts.core;
    if core.streaming {
        return Err(invalid(py));
    }
    let reader = &core.reader;
    let stage = match method {
        "fetchone" => "cursor.fetchone",
        "fetchmany" => "cursor.fetchmany",
        "fetchall" => "cursor.fetchall",
        "__anext__" => "cursor.__anext__",
        "scroll" => "cursor.scroll",
        _ => return Err(invalid(py)),
    };
    (|| {
        let read = read_plan(py, reader, method, args)?;
        parts.check_loop(py)?;
        let _guard = reader.operation(py)?;
        if core.retire_requested.load(SeqCst) {
            core.retire();
        }
        reader.open(py)?;
        match read {
            ReadPlan::Scroll(absolute) => {
                reader.scroll_owned(py, &args.get_item(0)?, absolute)?;
                Ok(py.None())
            }
            ReadPlan::Fetch(count, one) => read_buffered(py, reader, count, one, stage),
            ReadPlan::Other => Err(invalid(py)),
        }
    })()
    .map_err(|error| errors::at(py, error, stage))
}
enum ReadPlan {
    Fetch(Option<usize>, bool),
    Scroll(bool),
    Other,
}

fn read_plan(
    py: Python<'_>,
    reader: &Reader,
    method: &str,
    args: &Bound<'_, PyTuple>,
) -> PyResult<ReadPlan> {
    Ok(match method {
        "scroll" => ReadPlan::Scroll(Reader::scroll_absolute(
            py,
            &args.get_item(0)?,
            Some(&args.get_item(1)?),
        )?),
        "fetchall" => ReadPlan::Fetch(None, false),
        "fetchmany" => ReadPlan::Fetch(
            Some(reader.fetch_size(py, Some(&args.get_item(0)?))?),
            false,
        ),
        "__anext__" if reader.format.provider().is_some() => {
            ReadPlan::Fetch(Some(reader.fetch_size(py, None)?), true)
        }
        "fetchone" | "__anext__" => ReadPlan::Fetch(Some(1), true),
        _ => ReadPlan::Other,
    })
}
fn read_buffered(
    py: Python<'_>,
    reader: &Reader,
    count: Option<usize>,
    one: bool,
    stage: &str,
) -> PyResult<Py<PyAny>> {
    let value = reader.read_owned(py, count, one)?;
    if stage == "cursor.__anext__" && value.is_none() {
        return Err(PyStopAsyncIteration::new_err(()));
    }
    Ok(value.unbind())
}
struct CursorFlow {
    cursor: Py<PyAny>,
    method: &'static str,
    args: Py<PyTuple>,
    primary: Option<Py<PyAny>>,
    driver: Option<Py<Driver>>,
}
async_bridge::stepper!(CursorStep, CursorFlow, cursor, args, primary, driver);
impl CursorFlow {
    fn start<'py, const N: usize>(
        cursor: &Bound<'py, PyAny>,
        method: &'static str,
        args: [Bound<'py, PyAny>; N],
        primary: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = cursor.py();
        let args = crate::py_util::tuple_from_ready(py, args)?.unbind();
        Self {
            cursor: cursor.clone().unbind(),
            method,
            args,
            primary: primary.map(|v| v.clone().unbind()),
            driver: None,
        }
        .drive(py)
    }
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        let cursor = self.cursor.bind(py);
        let parts = parts(cursor)?;
        if self.driver.is_none() {
            if self.method == "enter" {
                parts.check_loop(py)?;
                parts.check_open(py)?;
                return Ok((true, self.cursor.clone_ref(py)));
            }
            if self
                .primary
                .as_ref()
                .is_some_and(|p| async_bridge::cancelled(p.bind(py)))
            {
                parts.check_loop(py)?;
                parts.abort_cursor();
                return Ok((true, py.None()));
            }
        }
        let result = (|| {
            if let Some(error) = error {
                return Err(error);
            }
            if self.driver.is_none() {
                let driver = Driver::new(
                    py,
                    parts.core.clone(),
                    parts.live.clone(),
                    self.method,
                    self.args.bind(py),
                )?;
                self.driver = Some(crate::py_util::py_new(py, driver)?);
            }
            let mut driver = self
                .driver
                .as_ref()
                .ok_or_else(|| invalid(py))?
                .bind(py)
                .try_borrow_mut()?;
            let value = driver.step(
                py,
                if reply.is_none() {
                    None
                } else {
                    Some(reply.cast::<Received>()?)
                },
            )?;
            Ok((driver.waiting.is_none(), value))
        })();
        if matches!(result, Ok((false, _))) {
            return result;
        }
        let cancelled = result
            .as_ref()
            .is_err_and(|e| async_bridge::cancelled(e.value(py).as_any()));
        if let Some(driver) = self.driver.take() {
            let mut driver = driver.bind(py).try_borrow_mut()?;
            if cancelled {
                driver.cancel(py);
            } else {
                driver.finish();
            }
        }
        if let Some(primary) = &self.primary
            && let Err(error) = result
        {
            if cancelled {
                parts.abort_cursor();
            } else if !primary.is_none(py)
                && !error.is_instance_of::<pyo3::exceptions::PyGeneratorExit>(py)
            {
                errors::additional_checked(
                    py,
                    &PyErr::from_value(primary.bind(py).clone()),
                    error,
                    "cursor.close",
                )?;
                return Ok((true, py.None()));
            }
            return Err(error);
        }
        result
    }
}
