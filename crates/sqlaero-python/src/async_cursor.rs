#![deny(unsafe_code)]
//! Loop-owned binding, result publication and suspended stream state.
use super::*;
use crate::{
    async_bridge::Operation,
    async_connection::{AsyncConnection, Job, Kind},
    connection::{self, CommandRole, ConnectionState, FailureOutcome},
    reader::StreamRows,
};
use pyo3::{
    exceptions::{PyStopAsyncIteration, PyTypeError},
    types::PyTuple,
};
use sqlaero_core::{
    protocol::{framing::WireError, local_infile::Source},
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
        conn.get().open(conn.py())?;
        let (format, streaming) = ConnectionState::selector(conn.py(), cursor, streaming)?;
        let prepared = prepared
            .0
            .as_ref()
            .map_or(Ok(false), |v| config::boolean(v, "prepared"))?;
        Ok(Self {
            format,
            streaming,
            prepared,
        })
    }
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
            $(module.setattr(stringify!($class),crate::class_type::<$class>(module.py())?)?;)*
            Ok(())
        }
        pub(crate) fn selector(py:Python<'_>,value:&Bound<'_,PyAny>)->Option<(CursorFormat,bool)>{
            $(if value.is(py.get_type::<$class>()){return Some((CursorFormat::$format,$stream));})*
            None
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
                    $((CursorFormat::$format,$stream)=>Ok(Py::new(py,$class{core,live})?.into_any()),)*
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
            live: Arc<Mutex<Option<Live>>>,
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
                let _guard = self.core.reader.operation(py)?;
                binding::synchronous_args(py, args.0.as_ref())?;
                self.core.mogrify(py, sql, args, many, itemize)
            }
            $(
                #[getter]
                #[doc = $doc]
                fn $name(&self, py: Python<'_>) -> PyResult<bool> {
                    self.core.decode_option(py, |options| options.$name)
                }
                #[setter]
                fn $set(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                    if self.core.streaming {
                        self.core.connection.get().open(py)?;
                    }
                    self.core
                        .set_decode_option(py, value, stringify!($name), |options, value| {
                            options.$name = value
                        })
                }
            )*
            #[getter]
            fn call_output_params<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.call_output_params(py)
            }
            #[getter]
            fn batch_row_count<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                self.core.batch_row_count(py)
            }
            #[getter]
            fn closed(&self) -> bool {
                self.core.closed() || (self.core.streaming && self.core.connection.get().native.is_closed())
            }
            /// Fixed native prepared-execution policy selected at creation.
            /// This is readable after close and does not imply an active handle.
            #[getter]
            fn prepared(&self) -> bool {
                self.core.prepared()
            }
            /// Positive fetchmany(None) size. Row cursors default to 1 (PEP 249), columnar cursors to 10_000.
            /// Reduce arraysize for wide rows to fit result_memory_limit and total_result_memory_limit.
            /// Local assignment sends no SQL, never changes existing decode
            /// policy, and fails after this Cursor is closed. Readable after close.
            #[getter]
            fn arraysize(&self, py: Python<'_>) -> PyResult<Py<PyInt>> {
                self.core.arraysize(py)
            }
            #[setter]
            fn set_arraysize(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                if self.core.streaming {
                    self.core.connection.get().open(py)?;
                }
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
                drop(lock(&self.live).take());
            }
            fn __repr__(&self) -> &'static str {
                concat!(stringify!($class), "()")
            }
            fn __reduce__(&self) -> PyResult<()> {
                Err(PyTypeError::new_err("cannot pickle an asynchronous cursor"))
            }
            fn _check_loop(&self, py: Python<'_>) -> PyResult<()> {
                self.core.connection.get().check(py)
            }
            fn _check(&self, py: Python<'_>) -> PyResult<()> {
                self._check_loop(py)?;
                self.core.reader.open(py)
            }
            fn _abort(&self) {
                self.core.connection.get().retire();
                self.core.retire();
                drop(lock(&self.live).take());
            }
            fn _cleanup(&self, py: Python<'_>, value: &Bound<'_, PyAny>, error: &Bound<'_, PyAny>) {
                errors::additional(
                    py,
                    &PyErr::from_value(value.clone()),
                    PyErr::from_value(error.clone()),
                    "cursor.close",
                );
            }
            fn _begin(&self, py: Python<'_>, method: &str, args: &Bound<'_, PyTuple>) -> PyResult<Driver> {
                self._check_loop(py)?;
                Driver::new(py, self.core.clone(), self.live.clone(), method, args)
            }
            fn __aiter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
                slf._check_loop(slf.py())?;
                Ok(slf)
            }
            fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor_enter", (slf,))
            }
            fn __aexit__<'py>(
                slf: &Bound<'py, Self>,
                _ty: &Bound<'py, PyAny>,
                value: &Bound<'py, PyAny>,
                _tb: &Bound<'py, PyAny>,
            ) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor_exit", (slf, value))
            }
            /// Execute bound SQL and return the first-result count when known.
            #[pyo3(text_signature = "($self, sql, args=..., *, many=False, itemize=True)")]
            #[pyo3(signature=(sql,args=Argument::default(),*,many=Argument::default(),itemize=Argument::default()))]
            fn execute<'py>(
                slf: &Bound<'py, Self>,
                sql: &Bound<'py, PyAny>,
                args: Argument<'py>,
                many: Argument<'py>,
                itemize: Argument<'py>,
            ) -> PyResult<Bound<'py, PyAny>> {
                slf.py().import("sqlaero._async_bridge")?.call_method1(
                    "_cursor",
                    (
                        slf,
                        "execute",
                        sql,
                        args.0.is_some(),
                        args.0,
                        many.0.is_some(),
                        many.0,
                        itemize.0.is_some(),
                        itemize.0,
                    ),
                )
            }
            /// Await the cursor operation on its owning loop.
            #[pyo3(signature=(sql,args))]
            fn executemany<'py>(
                slf: &Bound<'py, Self>,
                sql: &Bound<'py, PyAny>,
                args: &Bound<'py, PyAny>,
            ) -> PyResult<Bound<'py, PyAny>> {
                slf.py().import("sqlaero._async_bridge")?.call_method1(
                    "_cursor",
                    (slf, "executemany", sql, true, args, true, true, true, true),
                )
            }
            /// Await the cursor operation on its owning loop.
            #[pyo3(text_signature = "($self, sql, source, args=...)")]
            #[pyo3(signature=(sql,source,args=Argument::default()))]
            fn load_local<'py>(
                slf: &Bound<'py, Self>,
                sql: &Bound<'py, PyAny>,
                source: &Bound<'py, PyAny>,
                args: Argument<'py>,
            ) -> PyResult<Bound<'py, PyAny>> {
                slf.py().import("sqlaero._async_bridge")?.call_method1(
                    "_cursor",
                    (slf, "load_local", sql, args.0.is_some(), args.0, source),
                )
            }
            /// Await the cursor operation on its owning loop.
            #[pyo3(text_signature = "($self, proc_name, args=(), *, database=None, parameter_modes=None)")]
            #[pyo3(signature=(proc_name,args=Argument::default(),*,database=None,parameter_modes=None))]
            fn callproc<'py>(
                slf: &Bound<'py, Self>,
                proc_name: &Bound<'py, PyAny>,
                args: Argument<'py>,
                database: Option<&Bound<'py, PyAny>>,
                parameter_modes: Option<&Bound<'py, PyAny>>,
            ) -> PyResult<Bound<'py, PyAny>> {
                slf.py().import("sqlaero._async_bridge")?.call_method1(
                    "_cursor",
                    (
                        slf,
                        "callproc",
                        proc_name,
                        args.0.is_some(),
                        args.0,
                        database,
                        parameter_modes,
                    ),
                )
            }
            /// Await the cursor operation on its owning loop.
            #[pyo3(signature=(value,mode="relative"))]
            fn scroll<'py>(
                slf: &Bound<'py, Self>,
                value: &Bound<'py, PyAny>,
                mode: &str,
            ) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor", (slf, "scroll", value, mode))
            }
            /// Await the cursor operation on its owning loop.
            #[pyo3(signature=(size=None))]
            fn fetchmany<'py>(
                slf: &Bound<'py, Self>,
                size: Option<&Bound<'py, PyAny>>,
            ) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor", (slf, "fetchmany", size))
            }
            /// Fetch one row or one columnar record.
            fn fetchone<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor", (slf, "fetchone"))
            }
            /// Await the cursor operation on its owning loop.
            fn fetchall<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor", (slf, "fetchall"))
            }
            /// Await the cursor operation on its owning loop.
            fn close<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor", (slf, "close"))
            }
            /// Await the cursor operation on its owning loop.
            fn nextset<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor", (slf, "nextset"))
            }
            /// Await the cursor operation on its owning loop.
            fn __anext__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                slf.py()
                    .import("sqlaero._async_bridge")?
                    .call_method1("_cursor", (slf, "__anext__"))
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

use crate::call::flow::{Flow, Policy};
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
    Prepare(Prepare, u16),
    Refresh(Query),
}
impl Command {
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
            let _ = lease.finish();
        }
    }
}
// The native task takes one query step to its next delivery boundary.
// Python input continuations and result conversion stay with the loop driver.
pub(crate) struct Work {
    native: Arc<Native>,
    lease: OwnedLease,
    settling: Arc<AtomicBool>,
    command: Command,
    budget: IoBudget,
    limit: usize,
    rows: NonZeroUsize,
    flush: bool,
    input: Option<crate::local::Input>,
}
#[expect(
    clippy::large_enum_variant,
    reason = "The result is already stored inside the boxed reply; avoid a second allocation per stream event"
)]
enum Delivered {
    Event(Event),
    Prepared(u32),
}
pub(crate) struct Reply {
    permit: Permit,
    command: Command,
    budget: IoBudget,
    result: Result<Delivered, QueryError>,
    outcome: FailureOutcome,
    codec: Option<OutputCodec>,
}
#[pyclass(module = "sqlaero._sqlaero")]
struct Received {
    reply: Option<Box<Reply>>,
}
impl Reply {
    pub(crate) fn deliver(self: Box<Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(Py::new(py, Received { reply: Some(self) })?.into_any())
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
        let mut facts = native.facts.lock().map_err(|_| malformed())?;
        connection::apply_completion(&mut facts, completion, limit)?
    };
    if let Some(context) = reference {
        native.remember_context(context).map_err(|_| malformed())?;
    }
    Ok(())
}
impl Work {
    pub(crate) async fn drive(
        mut self,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> Box<Reply> {
        let mut codec = None;
        let result = self.exchange(gate, cancel, &mut codec).await;
        let mut outcome = FailureOutcome::NotSent;
        if result.is_err() {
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
                }
            } else if let Command::Prepare(prepare, _) = &self.command
                && prepare.received_server_err()
            {
                outcome = FailureOutcome::ServerErr;
            }
        }
        Box::new(Reply {
            permit: Permit {
                lease: Some(self.lease),
                settling: self.settling,
            },
            command: self.command,
            budget: self.budget,
            result,
            outcome,
            codec,
        })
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
        if let Command::Prepare(prepare, parameters) = &mut self.command {
            let statement = self.lease.prepare_async(prepare, &mut self.budget).await?;
            if !self.native.defer_statement(statement.id) {
                self.native.retire();
                return Err(malformed());
            }
            if statement.parameters != *parameters {
                return Err(WireError::Malformed("prepared parameter count changed").into());
            }
            return Ok(Delivered::Prepared(statement.id));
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
            *codec = self
                .native
                .facts
                .lock()
                .map_err(|_| malformed())?
                .metadata_codec();
        }
        let event = match (stream, managed) {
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

// An idle stream holds only the command identity, never a borrowed lease.
// The measured user interval is excluded once, on the next public entry.
struct Live {
    owner: Option<Arc<OwnedCommand>>,
    command: Option<Command>,
    budget: Option<IoBudget>,
    returned: Option<Instant>,
    rows: Option<StreamRows>,
    options: Options,
    first: bool,
    total: u128,
    boundary: bool,
    staged: Option<(StreamEvent, Option<OutputCodec>)>,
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
#[pyclass(module = "sqlaero._sqlaero")]
struct Driver {
    core: Arc<Core>,
    saved: Arc<Mutex<Option<Live>>>,
    live: Option<Live>,
    active: bool,
    stage: &'static str,
    action: Action,
    permit: Option<Permit>,
    plan: Option<Plan>,
    pending: Option<binding::Continuation>,
    input: Option<crate::local::Input>,
    collected: Collected,
    index: usize,
    source: std::ops::Range<usize>,
    flush: bool,
    waiting: Option<Arc<AtomicBool>>,
    deferred: Option<Py<PyAny>>,
    primary: Option<Py<PyAny>>,
    args: Option<Py<PyTuple>>,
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
        saved: Arc<Mutex<Option<Live>>>,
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
        core.reader.begin_operation(py)?;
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
            index: 0,
            source: 0..0,
            flush: false,
            waiting: None,
            deferred: None,
            primary: None,
            args: None,
            call_output: None,
        };
        driver
            .begin(py, method, args)
            .map_err(|e| errors::at(py, e, stage))?;
        Ok(driver)
    }
    fn begin(&mut self, py: Python<'_>, method: &str, args: &Bound<'_, PyTuple>) -> PyResult<()> {
        let core = &self.core;
        let conn = core.connection.get();
        if method == "close" && core.closed() {
            self.action = Action::Local(py.None());
            return Ok(());
        }
        core.reader.open(py)?;
        if method != "close" && core.streaming {
            conn.open(py)?;
        }
        let reader = &core.reader;
        if matches!(
            method,
            "execute" | "executemany" | "callproc" | "load_local"
        ) {
            conn.open(py)?;
            let budget = conn.runtime(py)?.timeouts.operation();
            let options = core.settings(py)?.options;
            let mut snapshot = reader.format.preflight(py, options, conn.output_types())?;
            if method == "load_local" {
                if core.prepared {
                    return Err(errors::client(
                        py,
                        ClientErrorCode::UnsupportedCapability,
                        "load_local cannot use prepared statements",
                    ));
                }
                let value = args.get_item(3)?;
                binding::synchronous_args(py, Some(&value))?;
                self.input = Some(crate::local::Input::resolve(py, &value, &budget)?);
            }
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
                first: true,
                total: 0,
                boundary: false,
                staged: None,
            });
            self.args = Some(args.clone().unbind());
            self.flush = true;
            self.prepare(py)?;
            let mut begun = false;
            self.core.handoff(py, &mut begun, &mut snapshot)?;
            drop(lock(&self.saved).take());
            return Ok(());
        }
        self.live = lock(&self.saved).take();
        if let Some(live) = &mut self.live
            && let Some(returned) = live.returned.take()
            && let Some(budget) = &mut live.budget
        {
            budget
                .exclude_idle(returned.elapsed())
                .map_err(|e| errors::timeout(py, e))?;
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
                let next = core.results(py)?.pending.take_next();
                if let Some(set) = next {
                    reader.end_set(py)?;
                    core.publish_set(py, set)?;
                    Action::Local(crate::py_util::bool_obj(py, true)?.into_any().unbind())
                } else {
                    Action::Next
                }
            }
            "scroll" => {
                let value = args.get_item(0)?;
                let mode = args.get_item(1)?;
                let mode = mode.extract::<&str>()?;
                if core.streaming {
                    let absolute = Reader::scroll_absolute(py, &value, mode)?;
                    let offset = reader.scroll_offset(py, &value, "scroll target out of range")?;
                    let current = reader.position(py)?;
                    let target = if absolute {
                        Some(offset)
                    } else {
                        offset.checked_add(current as i128)
                    }
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| {
                        pyo3::exceptions::PyIndexError::new_err("scroll target out of range")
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
                    reader.scroll_owned(py, &value, mode)?;
                    Action::Local(py.None())
                }
            }
            "fetchall" => Action::Read(None, false),
            "fetchmany" => Action::Read(
                Some(reader.fetch_size(py, Some(&args.get_item(0)?))?),
                false,
            ),
            "__anext__" if reader.format.provider().is_some() => {
                Action::Read(Some(reader.fetch_size(py, None)?), true)
            }
            _ => Action::Read(Some(1), true),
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
        if conn.facts(py)?.needs_context() {
            let bytes = connection::context_request(py, conn.max_send)?;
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
            let values = self.args.take().ok_or_else(|| invalid(py))?.into_bound(py);
            let sql = values
                .get_item(0)?
                .cast_into::<PyString>()
                .map_err(|_| PyTypeError::new_err("sql or proc_name must be str"))?;
            let args = if values.get_item(1)?.is_truthy()? {
                Some(values.get_item(2)?)
            } else {
                None
            };
            binding::synchronous_args(py, args.as_ref())?;
            if self.stage == "cursor.callproc" {
                let database = values.get_item(3)?;
                let modes = values.get_item(4)?;
                let prefix = if core.prepared || modes.is_none() {
                    ""
                } else {
                    crate::call::slot_prefix(py, conn)?
                };
                let plan = binding::call::NativeCall::new(
                    &sql,
                    args.as_ref(),
                    (!database.is_none()).then_some(&database),
                    (!modes.is_none()).then_some(&modes),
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
            let (many, itemize) = if self.input.is_some() {
                (false, true)
            } else {
                (
                    values.get_item(3)?.is_truthy()?
                        && config::boolean(&values.get_item(4)?, "many")?,
                    !values.get_item(5)?.is_truthy()?
                        || config::boolean(&values.get_item(6)?, "itemize")?,
                )
            };
            binding::Planner::new(&sql, args.as_ref(), many, itemize, mode, types, &control)?
        };
        if self.input.is_some() && planner.is_batch() {
            return Err(errors::client(
                py,
                ClientErrorCode::UnsupportedCapability,
                "load_local requires a single request",
            ));
        }
        let mut request = planner
            .next(py, &context, &control)?
            .ok_or_else(|| invalid(py))?;
        if !request.final_request {
            self.pending = Some(planner.suspend()?);
        }
        if !core.prepared {
            let (bytes, local) =
                crate::local::statement(py, request.bytes, &context, ansi, budget)?;
            request.bytes = bytes;
            if local != self.input.is_some() || (local && !conn.local_infile) {
                return Err(errors::client(
                    py,
                    ClientErrorCode::UnsupportedCapability,
                    "LOAD DATA LOCAL INFILE requires local_infile=True and an explicit load_local source",
                ));
            }
        }
        self.plan = Some(Plan::Sql(request));
        self.issue(py)
    }
    fn issue(&mut self, py: Python<'_>) -> PyResult<()> {
        let mut plan = self.plan.take().ok_or_else(|| invalid(py))?;
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        let conn = self.core.connection.get();
        self.index = 0;
        self.source = plan.request().source_rows.clone();
        if let Some(template) = plan.request().prepared.take() {
            let mut bytes = Vec::new();
            sqlaero_core::bind::writer::append(&mut bytes, &template.request, conn.max_send)
                .map_err(|e| errors::wire(py, e))?;
            let prepare = Prepare::new(
                bytes,
                conn.capabilities,
                conn.max_send,
                conn.max_receive,
                conn.result_limit,
                conn.native.result_pool.clone(),
            )
            .map_err(|e| errors::query(py, e))?;
            live.command = Some(Command::Prepare(prepare, template.parameters));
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
                    multi_statements: !self.core.prepared
                        && !plan.output_positions.is_empty()
                        && conn.facts(py)?.multi_statements.ok_or_else(|| {
                            errors::client(
                                py,
                                ClientErrorCode::SessionState,
                                "CALL requires a confirmed multi_statements policy",
                            )
                        })?,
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
    fn submit(&mut self, py: Python<'_>, limit: usize) -> PyResult<Py<PyAny>> {
        let conn = self.core.connection.get();
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        let budget = live.budget.take().ok_or_else(|| invalid(py))?;
        crate::control::checkpoint(py, Some(&budget))?;
        let mut permit = match self.permit.take() {
            Some(permit) => permit,
            None => Permit::acquire(py, conn, live.owner.as_ref())?,
        };
        let lease = permit.lease.take().ok_or_else(|| invalid(py))?;
        let slot = lease.slot();
        let command = live.command.take().ok_or_else(|| invalid(py))?;
        let input = if matches!(command, Command::Upload(_)) {
            self.input.take()
        } else {
            None
        };
        let work = Work {
            native: conn.native.clone(),
            lease,
            settling: permit.settling.clone(),
            command,
            budget,
            limit: conn.max_send,
            rows: NonZeroUsize::new(limit).unwrap_or(NonZeroUsize::MIN),
            flush: std::mem::take(&mut self.flush),
            input,
        };
        self.waiting = Some(permit.settling.clone());
        Ok(Py::new(
            py,
            Operation::session(
                conn.owner.clone_ref(py),
                Job::Cursor(Box::new(work)),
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
        let live = self.live.as_mut().ok_or_else(|| invalid(py))?;
        live.budget = Some(budget);
        let conn = self.core.connection.get();
        let result = match result {
            Ok(result) => result,
            Err(e) => {
                let error = errors::query_with_codec(py, e, codec);
                if let Some((query, ..)) = command.query() {
                    crate::local::failure(py, query, &error);
                }
                errors::note(py, &error, outcome.diagnostic());
                errors::note(py, &error, self.collected.prefix.diagnostic());
                if let Command::Call(flow) = &mut command {
                    if let Some(primary) = self.primary.take() {
                        let primary = PyErr::from_value(primary.into_bound(py));
                        errors::additional(py, &primary, error, "clearing private CALL slots");
                        conn.retire();
                        return Err(primary);
                    }
                    if flow.rescue(py, conn, &error) {
                        live.command = Some(command);
                        self.primary = Some(error.into_value(py).into_any());
                        return Ok(());
                    }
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
            Delivered::Prepared(id) => {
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
                facts
                    .confirm_context(&rows)
                    .map_err(|e| errors::wire(py, e))?;
                let context = facts
                    .execution_context(conn.max_send)
                    .map_err(|_| invalid(py))?;
                drop(facts);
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
                        if let Some(primary) = self.primary.take() {
                            let primary = PyErr::from_value(primary.into_bound(py));
                            errors::additional(py, &primary, error, "clearing private CALL slots");
                            conn.retire();
                            return Err(primary);
                        }
                        if flow.rescue(py, conn, &error) {
                            live.command = Some(command);
                            self.primary = Some(error.into_value(py).into_any());
                            return Ok(());
                        }
                        return Err(error);
                    }
                };
            }
            _ => (),
        }
        let finished = command.finished();
        if !finished {
            live.command = Some(command);
        }
        let Some(event) = event else {
            if finished && let Some(value) = self.deferred.take() {
                self.action = Action::Local(value);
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
                if self.index == 0 {
                    self.collected
                        .first_response(py, &response, self.pending.is_none())?;
                    self.collected
                        .prefix
                        .record(self.source.clone(), &response)
                        .map_err(|e| errors::wire(py, e))?;
                    live.total = self.collected.total;
                }
                self.collected
                    .chain
                    .push(NativeSet {
                        response,
                        names_codec,
                        options: live.options,
                        request_index: self.collected.prefix.commands.saturating_sub(1),
                        set_index: self.index,
                    })
                    .map_err(|e| output::memory(py, e))?;
                self.index += 1;
                if finished && self.pending.is_some() {
                    return self.prepare(py);
                }
            }
            Event::Stream(event) => {
                if matches!(self.action, Action::Execute) && self.collected.prefix.commands > 0 {
                    live.staged = Some((event, codec));
                    return self.publish(py, true);
                }
                self.stream_event(py, event, codec)?;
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
                if !discard {
                    live.rows = Some(core.reader.stream_header(
                        py,
                        header,
                        live.options,
                        codec.ok_or_else(|| invalid(py))?,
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
                let count = total_rows
                    .map_or_else(|| u128::from(completion.affected_rows()), |n| n as u128);
                if live.first {
                    live.total += count;
                    core.results(py)?.batch = Some(live.total);
                    live.first = false;
                }
                if !discard {
                    *core.counters(py)? = Some(Counts {
                        rows: count,
                        last_id: completion.last_insert_id(),
                        warnings: u128::from(completion.warnings()),
                    });
                    if let Some(rows) = &mut live.rows {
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
        let batch = (!stream || !live.first).then_some(live.total);
        if let Some(set) = self.collected.chain.take_next() {
            self.core.publish_set(py, set)?;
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
        self.action = Action::Local(output::optional_count(py, batch)?.unbind());
        Ok(())
    }
    fn advance(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if self.primary.is_some() {
            if self
                .live
                .as_ref()
                .is_some_and(|live| live.command.is_some())
            {
                return self.submit(py, 1);
            }
            let primary = self.primary.take().ok_or_else(|| invalid(py))?;
            return Err(PyErr::from_value(primary.into_bound(py)));
        }
        if matches!(self.action, Action::Next)
            && let Some((event, codec)) = self.live.as_mut().and_then(|l| l.staged.take())
        {
            self.core.reader.end_set(py)?;
            if let Some(live) = &mut self.live {
                live.boundary = true;
            }
            self.stream_event(py, event, codec)?;
        }
        if matches!(self.action, Action::Local(_))
            && self.live.as_ref().is_some_and(
                |l| matches!(&l.command,Some(Command::Call(flow)) if flow.call_completed()),
            )
            && let Action::Local(value) = std::mem::replace(&mut self.action, Action::Execute)
        {
            self.deferred = Some(value);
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
                *remaining -= reader.skip_stream_cached(py, rows, *remaining)?;
                if *remaining == 0 {
                    return Ok(py.None());
                }
                if rows.is_complete() {
                    return Err(pyo3::exceptions::PyIndexError::new_err(
                        "scroll target exceeds the result",
                    ));
                }
                let limit = (*remaining).min(1024);
                self.submit(py, limit)
            }
            Action::Read(count, one) => {
                let value = if let Some(live) = &mut self.live
                    && let Some(rows) = &mut live.rows
                {
                    if !rows.is_complete() && count.is_none_or(|n| rows.available() < n) {
                        let limit =
                            count.map_or(1024, |n| n.saturating_sub(rows.available()).min(1024));
                        return self.submit(py, limit);
                    }
                    reader.stream_read(
                        py,
                        rows,
                        *count,
                        *one,
                        live.budget.as_ref().ok_or_else(|| invalid(py))?,
                        || core.connection.get().open(py),
                    )?
                } else {
                    reader.read_owned(py, *count, *one)?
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
        self.core.connection.get().check(py)?;
        (|| {
            if let Some(received) = reply {
                let reply = received
                    .try_borrow_mut()?
                    .reply
                    .take()
                    .ok_or_else(|| invalid(py))?;
                self.accept(py, *reply)?;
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
                let owner = permit.finish(py)?;
                if let Some(live) = &mut self.live {
                    live.owner = owner;
                }
            }
            Ok(value)
        })()
        .map_err(|error| {
            if let Some(primary) = self.primary.take() {
                let primary = PyErr::from_value(primary.into_bound(py));
                self.core.connection.get().retire();
                errors::additional(py, &primary, error, "clearing private CALL slots");
                return errors::at(py, primary, self.stage);
            }
            if self.stage == "cursor.close" {
                self.core.retire();
            }
            if self.collected.prefix.commands != 0 && matches!(self.action, Action::Execute) {
                errors::note(py, &error, self.collected.prefix.diagnostic());
                if let Err(secondary) = self.publish(py, true) {
                    errors::additional(py, &error, secondary, "cursor.publish_prefix");
                }
            }
            errors::at(py, error, self.stage)
        })
    }
    fn finish(&mut self) {
        if !std::mem::take(&mut self.active) {
            return;
        }
        if self.primary.is_some() {
            self.core.connection.get().retire();
        }
        self.permit = None;
        if let Some(mut live) = self.live.take()
            && self.waiting.is_none()
            && live.budget.is_some()
            && !self.core.closed()
            && (live.rows.is_some() || live.owner.is_some() || live.staged.is_some())
        {
            live.returned = Some(Instant::now());
            *lock(&self.saved) = Some(live);
        }
        self.core.reader.finish_operation();
    }
    fn __traverse__(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(self.args.as_ref())?;
        visit.call(self.deferred.as_ref())?;
        visit.call(self.primary.as_ref())?;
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
        self.pending = None;
        self.args = None;
        self.primary = None;
        self.deferred = None;
    }
}
