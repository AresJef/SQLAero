#![deny(unsafe_code)]
//! Loop-bound asynchronous connections. Python input and delivery stay on the loop.
use crate::{
    async_bridge::{self, Acquire, BoundLoop, Operation, Step},
    async_pool, async_rt, config,
    connect_options::{ConnectOptions, ParseMode, RawConnectArgs},
    connection::{self, CommandRole, ConnectionState, FailureOutcome, SessionSettings},
    errors,
    input::{ScalarTypes, unicode},
    target::mysql::{command, text},
};
use pyo3::{
    exceptions::PyTypeError,
    prelude::*,
    types::{PyDict, PyTuple},
};
use sqlaero_core::{
    bind::writer,
    charset::{codec::CodecError, output::OutputCodec},
    config::connect::ConnectConfig,
    protocol::{CapabilityFlags, StatusFlags, framing::WireError},
    result::{decode::Options, text::Response},
    session::{
        connect::{ConnectError, ConnectParams, ConnectTls, Endpoint, Establish, PublicKeySource},
        initialize::{self, Initialize, InitializeError},
        query::{CommandConfirmation, Query, QueryError},
        shared::{AccessError, Connection as Native, OwnedLease},
    },
    transport::{
        asynchronous::{AsyncBlockingGate, CancelGate},
        channel::ChannelError,
        deadline::{IoBudget, TimeoutKind},
        tls::ConfigError,
    },
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};

// Keep each command and its diagnostic stage tied to one variant.
macro_rules! command_kinds {
    ($($kind:ident => $method:ident),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Kind { $($kind,)+ Initialize }

        impl Kind {
            fn stage(self) -> &'static str {
                match self {
                    $(Self::$kind => concat!("connection.", stringify!($method)),)+
                    Self::Initialize => "connect",
                }
            }
        }
    };
}
command_kinds! {
    Close => close,
    Begin => begin,
    Commit => commit,
    Rollback => rollback,
    SetAutocommit => set_autocommit,
    CreateSavepoint => create_savepoint,
    RollbackToSavepoint => rollback_to_savepoint,
    ReleaseSavepoint => release_savepoint,
    ShowWarnings => show_warnings,
    Ping => ping,
    SetMultiStatements => set_multi_statements,
    SetNetReadTimeout => set_net_read_timeout,
    SetNetWriteTimeout => set_net_write_timeout,
    SetWaitTimeout => set_wait_timeout,
    SetInnodbLockWaitTimeout => set_innodb_lock_wait_timeout,
}

/// Return a single-use awaitable acquisition without opening a socket or capturing a loop.
#[pyfunction]
#[pyo3(signature=(*args, **kwargs),text_signature="(options=..., /, *, user=..., password=None, host='127.0.0.1', port=3306, database=None, unix_socket=None, ssl=None, server_public_key=None, compression=None, multi_statements=True, local_infile=False, charset=None, collation=None, autocommit=True, sql_mode=None, init_sql=None, connect_timeout=10, read_timeout=None, write_timeout=None, operation_timeout=None, tcp_keepalive=60, net_read_timeout=None, net_write_timeout=None, wait_timeout=None, innodb_lock_wait_timeout=None, decode_json=False, decode_geometry=False, decode_vector=False, decode_set=False, decode_bit=False, use_decimal=True, use_timedelta=True, decode_text_strict=True, decode_date_strict=True, max_allowed_packet='64MB', max_received_packet='64MB', result_memory_limit='256MB', total_result_memory_limit='512MB', statement_cache_size=64)")]
pub(crate) fn aconnect<'py>(
    py: Python<'py>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Acquire> {
    let (config, key) = if args.is_empty() {
        let parsed = RawConnectArgs::from_kwargs(py, kwargs, "aconnect")?
            .parse(py, ParseMode::AsyncDirectConnect)?;
        (Arc::new(parsed.config), parsed.raw_key)
    } else {
        if args.len() != 1 || kwargs.is_some_and(|k| !k.is_empty()) {
            return Err(crate::errors::builtin_message::<PyTypeError>(
                py,
                "aconnect() accepts one positional ConnectOptions or keyword arguments",
            ));
        }
        (
            args.get_item(0)?
                .cast::<ConnectOptions>()?
                .get()
                .config
                .clone(),
            None,
        )
    };
    Ok(Acquire::new(
        crate::py_util::py_new(
            py,
            Factory {
                config,
                key: Mutex::new(key),
            },
        )?
        .into_any(),
    ))
}

/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<ConnectionStep>(py)?;
    crate::class_type::<Factory>(py)?;
    Ok(())
}

#[pyclass(frozen)]
struct Factory {
    config: Arc<ConnectConfig>,
    key: Mutex<Option<PublicKeySource>>,
}
#[pymethods]
impl Factory {
    fn __call__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        ConnectionFlow {
            settlement: None,
            owner: slf.clone().into_any().unbind(),
            phase: Phase::Dial,
            value: None,
        }
        .drive(slf.py())
    }
    fn start(&self, py: Python<'_>) -> PyResult<Operation> {
        let owner = crate::py_util::py_new(py, BoundLoop::new(py)?)?;
        let key = self
            .key
            .lock()
            .map_err(|poison| {
                drop(poison);
                errors::internal_state(py, "connection key ownership is unavailable")
            })?
            .take();
        dial(py, owner, &self.config, key, None, None)
    }
}
pub(crate) fn dial(
    py: Python<'_>,
    owner: Py<BoundLoop>,
    config: &Arc<ConnectConfig>,
    key: Option<PublicKeySource>,
    socket: Option<Arc<AtomicBool>>,
    outer: Option<&IoBudget>,
) -> PyResult<Operation> {
    let input = config.inputs();
    let t = input.timeouts;
    let mut budget = IoBudget::new(TimeoutKind::Connect, t.connect, t.read, t.write);
    if let Some(limit) = outer {
        budget
            .cap_total(limit)
            .map_err(|e| errors::timeout(py, e))?;
    }
    let name = config
        .tls_target()
        .map(|target| connection::tls_name(py, target))
        .transpose()?;
    let mut params = connection::connect_params(py, input, None)?;
    params.server_public_key = key;
    let job = Job::Dial(crate::py_util::boxed(
        py,
        Dial {
            ready: crate::py_util::boxed(py, None)?,
            config: config.clone(),
            params,
            socket,
            budget,
            name,
            init: connection::init_options(py, input)?,
        },
    )?);
    Ok(Operation::session(owner, job, None, Arc::default()))
}
pub(crate) struct Dial {
    ready: Box<Option<initialize::Ready>>,
    socket: Option<Arc<AtomicBool>>,
    config: Arc<ConnectConfig>,
    params: ConnectParams,
    budget: IoBudget,
    name: Option<rustls_pki_types::ServerName<'static>>,
    init: initialize::Options,
}
pub(crate) enum Job {
    Reset(
        Arc<ConnectConfig>,
        Box<Initialize>,
        Box<Option<initialize::Ready>>,
    ),
    Dial(Box<Dial>),
    Cursor(Box<crate::async_cursor::Work>),
    Command(Box<Command>),
}
pub(crate) enum Failure {
    Tls(ConfigError),
    Setup(InitializeError),
    Query(QueryError),
    Context(sqlaero_core::session::state::ContextError),
    SavepointEncoding(String, &'static str, CodecError),
    ActiveTransaction,
    Inactive,
}
impl From<QueryError> for Failure {
    fn from(e: QueryError) -> Self {
        Self::Query(e)
    }
}
impl From<ConnectError> for Failure {
    fn from(e: ConnectError) -> Self {
        Self::Setup(e.into())
    }
}
pub(crate) enum Delivery {
    Connected(Arc<ConnectConfig>, Box<Option<initialize::Ready>>, bool),
    Cursor(Box<Option<crate::async_cursor::Reply>>),
    Done,
    Alive(bool),
    Warnings(Box<Option<Response>>, Options, IoBudget),
    Failed(Failure, &'static str, Option<Progress>),
}
#[derive(Default)]
pub(crate) struct ControlOutcome {
    outcome: Mutex<FailureOutcome>,
    rollback_sent: Arc<AtomicBool>,
}

impl ControlOutcome {
    pub(crate) fn reset(&self) -> Result<(), WireError> {
        self.rollback_sent.store(false, SeqCst);
        self.set(FailureOutcome::NotSent)
    }
    pub(crate) fn get(&self) -> Result<FailureOutcome, WireError> {
        let outcome = *self.outcome.lock().map_err(|_| WireError::Poisoned)?;
        // Coroutine destruction can revoke the task before query_async returns.
        // A first write fills only that gap and never overrides a known reply.
        if matches!(outcome, FailureOutcome::NotSent) && self.rollback_sent.load(SeqCst) {
            Ok(FailureOutcome::Sending)
        } else {
            Ok(outcome)
        }
    }
    fn set(&self, outcome: FailureOutcome) -> Result<(), WireError> {
        *self.outcome.lock().map_err(|_| WireError::Poisoned)? = outcome;
        Ok(())
    }
    pub(crate) fn confirmed(&self) -> bool {
        matches!(self.get(), Ok(FailureOutcome::Confirmed))
    }
}

pub(crate) struct Progress {
    kind: Kind,
    codec: Option<OutputCodec>,
    outcome: FailureOutcome,
    confirmed: Option<CommandConfirmation>,
    init: Option<usize>,
    executed: bool,
    completed_sets: usize,
}

impl Progress {
    fn annotate(&self, py: Python<'_>, error: &PyErr) {
        // COM_QUIT has no response and exposes no Query framing progress.
        if self.kind == Kind::Close {
            return;
        }
        errors::note(py, error, self.outcome.diagnostic());
        if let Some(sql) = self.kind.transaction_sql() {
            self.outcome.note_transaction(py, error, sql);
        }
        if let Some(index) = self.init {
            connection::note_init(py, error, index, self.executed);
            if self.completed_sets > 0 && !self.executed {
                errors::note_format(
                    py,
                    error,
                    format_args!(
                        "{} earlier result sets completed in the current initialization unit.",
                        self.completed_sets
                    ),
                );
            }
        }
    }
}

impl Kind {
    pub(crate) fn managed_stage(self) -> &'static str {
        match self {
            Self::Begin => "transaction.enter",
            Self::Commit => "transaction.commit",
            Self::Rollback => "transaction.rollback",
            _ => self.stage(),
        }
    }
    fn transaction_sql(self) -> Option<&'static [u8]> {
        match self {
            Self::Begin => Some(b"START TRANSACTION"),
            Self::Commit => Some(b"COMMIT AND NO CHAIN NO RELEASE"),
            Self::Rollback => Some(b"ROLLBACK AND NO CHAIN NO RELEASE"),
            _ => None,
        }
    }
}

impl Job {
    pub(crate) async fn drive(self, cancel: &CancelGate) -> Delivery {
        let stage = match &self {
            Self::Reset(..) => "pool.reset",
            Self::Dial(_) => "connect",
            Self::Cursor(_) => "cursor.execute",
            Self::Command(command) if command.managed_outcome.is_some() => {
                command.kind.managed_stage()
            }
            Self::Command(command) => command.kind.stage(),
        };
        let Some(gate) = async_rt::current_blocking_gate() else {
            return Delivery::Failed(Failure::Inactive, stage, None);
        };
        match self {
            Self::Reset(config, setup, mut output) => {
                match setup.advance_async(&gate, cancel).await {
                    Ok(ready) => {
                        *output = Some(ready);
                        Delivery::Connected(config, output, true)
                    }
                    Err(error) => Delivery::Failed(Failure::Setup(error), stage, None),
                }
            }
            Self::Cursor(work) => Delivery::Cursor(work.drive(&gate, cancel).await),
            Self::Dial(dial) => dial
                .run(&gate, cancel)
                .await
                .unwrap_or_else(|e| Delivery::Failed(e, stage, None)),
            Self::Command(command) => {
                #[cfg(test)]
                async_rt::fault_tests::before_command(command.kind).await;
                let mut progress = Progress {
                    kind: command.kind,
                    codec: None,
                    outcome: FailureOutcome::NotSent,
                    confirmed: None,
                    init: command.init.as_ref().map(|init| init.index),
                    executed: false,
                    completed_sets: 0,
                };
                let native = command.native.clone();
                let multi = command.multi;
                match command.run(&gate, &mut progress).await {
                    Ok(delivery) => delivery,
                    // A ping covers deferred statement releases as well as COM_PING.
                    Err(Failure::Query(error))
                        if progress.kind == Kind::Ping && connection::unavailable(&error) =>
                    {
                        native.retire();
                        Delivery::Alive(false)
                    }
                    Err(error) => {
                        // Retirement clears mutable facts. Restore only a verified final ACK.
                        if let Some(ack) = progress.confirmed
                            && let Ok(mut facts) = native.lock_facts()
                        {
                            facts.status = Some(ack.status());
                            if let Some(enabled) = multi {
                                facts.multi_statements = Some(enabled);
                            }
                        }
                        Delivery::Failed(error, stage, Some(progress))
                    }
                }
            }
        }
    }
}
impl Dial {
    async fn run(
        mut self,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> Result<Delivery, Failure> {
        let input = self.config.inputs();
        let unix = matches!(input.endpoint, Endpoint::Unix(_));
        let client = gate
            .resolve_tls(input.tls_policy.clone(), unix, &mut self.budget, cancel)
            .await
            .map_err(ChannelError::from)
            .map_err(ConnectError::from)?
            .map_err(Failure::Tls)?;
        if let Some(name) = self.name {
            let (minimum, maximum) = input.tls_policy.versions();
            self.params.tls = Some(ConnectTls {
                minimum,
                maximum,
                name,
                config: client.ok_or(Failure::Inactive)?,
            });
        }
        let job = Establish::new_async_with_key(
            self.params,
            self.budget,
            input.server_public_key.clone(),
            gate,
            cancel,
        )
        .await?;
        if let Some(socket) = &self.socket {
            socket.store(true, SeqCst);
        }
        let ready = Initialize::new(job, self.init)
            .advance_async(gate, cancel)
            .await
            .map_err(Failure::Setup)?;
        *self.ready = Some(ready);
        Ok(Delivery::Connected(
            self.config,
            self.ready,
            self.socket.is_some(),
        ))
    }
}
impl Delivery {
    pub(crate) fn remote_failure(&self) -> bool {
        match self {
            Self::Failed(Failure::Query(error), _, _) => crate::pool::remote_query(error),
            Self::Failed(Failure::Setup(error), _, _) => crate::pool::remote_setup(error),
            _ => false,
        }
    }
    pub(crate) fn deliver(self, py: Python<'_>, owner: Py<BoundLoop>) -> PyResult<Py<PyAny>> {
        match self {
            Self::Cursor(reply) => crate::async_cursor::Reply::deliver(reply, py),
            Self::Done => Ok(py.None()),
            Self::Alive(alive) => Ok(crate::py_util::bool_obj(py, alive)?.into_any().unbind()),
            Self::Connected(config, mut ready, pooled) => AsyncConnection::connected(
                py,
                owner,
                &config,
                ready.take().ok_or_else(|| async_rt::internal(py))?,
                pooled,
            )
            .map_err(|e| errors::at(py, e, "connect")),
            Self::Warnings(mut response, options, budget) => (|| {
                let Response::Rows(rows) = response.take().ok_or_else(|| async_rt::internal(py))?
                else {
                    return Err(errors::wire(
                        py,
                        WireError::Malformed("SHOW WARNINGS returned no row result"),
                    ));
                };
                let types = ScalarTypes::from_module(&connection::native_module(py)?)?;
                Ok(crate::diagnostics::warnings(
                    py,
                    rows,
                    types.get().output_types().get(),
                    options,
                    &budget,
                )?
                .into_any()
                .unbind())
            })()
            .map_err(|e| {
                errors::note(py, &e, FailureOutcome::Confirmed.diagnostic());
                errors::at(py, e, Kind::ShowWarnings.stage())
            }),
            Self::Failed(failure, stage, progress) => {
                let error = match failure {
                    Failure::Tls(e) => config::tls_config_error(py, e),
                    Failure::Setup(e) => errors::initialize(py, e),
                    Failure::Query(e) => {
                        errors::query_with_codec(py, e, progress.as_ref().and_then(|p| p.codec))
                    }
                    Failure::Context(error) => errors::context_error(py, error),
                    Failure::SavepointEncoding(name, encoding, error) => {
                        let source =
                            unicode::from_utf8(py, &name, &crate::control::Control::unlimited())?;
                        text::codec_error(&source, &name, encoding, error, None)
                    }
                    Failure::ActiveTransaction => errors::client(
                        py,
                        sqlaero_core::error::ClientErrorCode::SessionState,
                        "Managed entry requires a confirmed idle transaction state",
                    ),
                    Failure::Inactive => {
                        errors::internal_state(py, "inactive asynchronous runtime")
                    }
                };
                if let Some(progress) = progress {
                    progress.annotate(py, &error);
                }
                Err(errors::at(py, error, stage))
            }
        }
    }
}

pub(crate) struct Registration {
    checkout: Mutex<Option<async_pool::Checkout>>,
    deferred: Mutex<Option<async_pool::Checkout>>,
    active: Mutex<std::sync::Weak<sqlaero_core::session::shared::SharedOperationSlot>>,
    native: Arc<Native>,
    detached: AtomicBool,
}
impl Registration {
    pub(crate) fn retire(&self) {
        self.native.retire();
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade();
        if let Some(slot) = active {
            slot.cancel();
        }
    }

    // Consume the unique ticket at retirement. A later cancellation or close
    // cannot reclassify a failed exchange once the ticket is gone.
    pub(crate) fn discard_closed(&self, cancelled: bool) {
        if self.native.is_closed() {
            let checkout = self
                .checkout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(ticket) = checkout {
                ticket.discard(cancelled);
            }
        }
    }
    fn finish_deferred(&self) {
        let ticket = self
            .deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(ticket) = ticket {
            self.native.retire();
            ticket.discard(false);
        }
    }
}
impl async_rt::ForkTransport for Registration {
    #[cfg(unix)]
    fn detach_to_std(&self) -> bool {
        if self.detached.load(SeqCst) {
            return true;
        }
        if self.native.detach_to_std().is_err() {
            self.retire();
            return false;
        }
        self.detached.store(true, SeqCst);
        true
    }
    #[cfg(unix)]
    fn retire_in_child(&self) {
        self.native.retire();
    }
}
struct Initialization {
    units: Arc<Vec<String>>,
    index: usize,
    budget: IoBudget,
}

/// A MySQL session bound to its original process and running event loop.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct AsyncConnection {
    state: ConnectionState,
    pub(crate) owner: Py<BoundLoop>,
    registration: Arc<Registration>,
    pub(crate) entry_pending: AtomicBool,
    pub(crate) capabilities: CapabilityFlags,
    initial: Arc<Mutex<Option<Initialization>>>,
}
impl std::ops::Deref for AsyncConnection {
    type Target = ConnectionState;
    fn deref(&self) -> &ConnectionState {
        &self.state
    }
}
impl Drop for AsyncConnection {
    fn drop(&mut self) {
        self.retire();
        self.leak();
    }
}
impl AsyncConnection {
    pub(crate) fn cancel_closed(&self) {
        self.registration.discard_closed(true);
    }
    pub(crate) fn checkout(&self) -> &Mutex<Option<async_pool::Checkout>> {
        &self.registration.checkout
    }
    pub(crate) fn retire(&self) {
        self.registration.retire();
    }
    pub(crate) fn schedule_disposal(&self) {
        self.schedule();
    }

    fn connected(
        py: Python<'_>,
        owner: Py<BoundLoop>,
        config: &ConnectConfig,
        ready: initialize::Ready,
        pooled: bool,
    ) -> PyResult<Py<PyAny>> {
        let input = config.inputs();
        let capabilities = ready.transport.capabilities;
        let (native, budget) =
            Native::with_retained_budget(ready, input.limits.total_result_memory_limit);
        crate::control::check(py, &budget)?;
        let initial = (!input.init_sql.is_empty()).then(|| Initialization {
            units: input.init_sql.clone(),
            index: 0,
            budget,
        });
        Ok(Self::wrap_native(py, owner, config, native, capabilities, initial, pooled)?.into_any())
    }
    pub(crate) fn from_physical(
        py: Python<'_>,
        owner: Py<BoundLoop>,
        config: &ConnectConfig,
        entry: sqlaero_core::session::shared::PhysicalSession,
    ) -> PyResult<Py<Self>> {
        let caps = entry.value.wire().capabilities;
        let native = Native::from_physical(entry, config.inputs().limits.total_result_memory_limit);
        Self::wrap_native(py, owner, config, native, caps, None, true)
    }
    fn wrap_native(
        py: Python<'_>,
        owner: Py<BoundLoop>,
        config: &ConnectConfig,
        native: Native,
        capabilities: CapabilityFlags,
        initial: Option<Initialization>,
        pooled: bool,
    ) -> PyResult<Py<Self>> {
        let input = config.inputs();
        let state = connection::wrap_state(
            &connection::native_module(py)?,
            native,
            &SessionSettings {
                tcp_keepalive: input.endpoint.tcp_keepalive(),
                policy: &input.tls_policy,
                timeouts: input.timeouts,
                decode: input.decode,
                limits: input.limits,
                init_sql: &input.init_sql,
            },
            config
                .tls_target()
                .and_then(|t| t.diagnostic_name.as_deref()),
            matches!(input.endpoint, Endpoint::Unix(_)),
        )?;
        if !pooled {
            state.facts(py)?.mark_standalone();
        }
        let registration = Arc::new(Registration {
            checkout: Mutex::default(),
            deferred: Mutex::default(),
            active: Mutex::default(),
            native: state.native.clone(),
            detached: AtomicBool::new(false),
        });
        let owner = if pooled {
            let mut bound = BoundLoop::new(py)?;
            bound.notifications = owner.get().notifications.clone();
            bound.pooled = Some(Arc::downgrade(&registration));
            crate::py_util::py_new(py, bound)?
        } else {
            owner
        };
        let entry: Arc<dyn async_rt::ForkTransport> = registration.clone();
        async_rt::register_transport(py, Arc::downgrade(&entry))?;
        crate::py_util::py_new(
            py,
            Self {
                state,
                owner,
                registration,
                entry_pending: AtomicBool::default(),
                capabilities,
                initial: Arc::new(Mutex::new(initial)),
            },
        )
    }
    pub(crate) fn check_pid(&self, py: Python<'_>) -> PyResult<()> {
        if self.inherited() {
            self.native.retire();
            return self.owner.get().check(py);
        }
        Ok(())
    }
    pub(crate) fn check(&self, py: Python<'_>) -> PyResult<()> {
        self.check_pid(py)?;
        self.owner.get().check(py)
    }
    pub(crate) fn coroutine<'py>(
        slf: &Bound<'py, Self>,
        kind: Kind,
        value: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ConnectionFlow::start(slf, Phase::Command(kind), value)
    }
    fn lease(&self, py: Python<'_>, kind: Kind) -> PyResult<(OwnedLease, Arc<AtomicBool>)> {
        self.acquire_owned(py, kind, None)
    }
    pub(crate) fn reattach(&self, py: Python<'_>) -> PyResult<()> {
        if self.registration.detached.load(SeqCst) {
            async_rt::ensure_runtime(py)?.reattach(&self.native)?;
            self.registration.detached.store(false, SeqCst);
        }
        Ok(())
    }
    // A busy exit cannot retire the wire until the command already using it
    // has finished. Recheck after installing the ticket to cover a concurrent ACK.
    pub(crate) fn discard_on_finish(&self, ticket: async_pool::Checkout) {
        *self
            .registration
            .deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ticket);
        if !matches!(self.native.try_close_command(), Err(AccessError::Busy)) {
            self.registration.finish_deferred();
        }
    }
    pub(crate) fn check_projection(&self, py: Python<'_>) -> PyResult<()> {
        self.check_pid(py)?;
        self.check_entry(py)
    }
    pub(crate) fn check_entry(&self, py: Python<'_>) -> PyResult<()> {
        if self.entry_pending.load(SeqCst) {
            return Err(errors::access(py, AccessError::Busy));
        }
        Ok(())
    }
    pub(crate) fn acquire_owned(
        &self,
        py: Python<'_>,
        kind: Kind,
        owner: Option<&Arc<sqlaero_core::session::shared::OwnedCommand>>,
    ) -> PyResult<(OwnedLease, Arc<AtomicBool>)> {
        self.check_entry(py)?;
        self.reattach(py)?;
        let settling = Arc::new(AtomicBool::new(true));
        struct Settlement(Arc<AtomicBool>);
        impl Drop for Settlement {
            fn drop(&mut self) {
                self.0.store(false, SeqCst);
            }
        }
        fn with_ticket<T, R>(
            py: Python<'_>,
            acquire: impl FnOnce(sqlaero_core::session::shared::OperationSettlement<T>) -> R,
            callback: impl FnOnce(T) + Send + 'static,
        ) -> PyResult<R> {
            Ok(acquire(crate::py_util::boxed(py, callback)?))
        }
        let done = Settlement(settling.clone());
        let native = self.native.clone();
        let registration = self.registration.clone();
        let lease = with_ticket(
            py,
            |ticket| self.native.try_owned_tracked(owner, ticket),
            move |outcome| {
                let _done = done;
                if !outcome.restored()
                    && kind != Kind::Close
                    && let Ok(mut facts) = native.lock_facts()
                {
                    facts.invalidate_unconfirmed();
                    if kind == Kind::SetMultiStatements {
                        facts.multi_statements = None;
                    }
                }
                if !outcome.restored() {
                    registration.discard_closed(outcome.cancelled());
                }
                registration.finish_deferred();
            },
        )?
        .map_err(|e| errors::access(py, e))?;
        // Cover a BEGIN that acquired and finished between the check and lease.
        self.check_entry(py)?;
        *self.registration.active.lock().map_err(|poison| {
            drop(poison);
            self.native.retire();
            errors::internal_state(py, "active command registration is poisoned")
        })? = Arc::downgrade(&lease.slot());
        Ok((lease, settling))
    }
    pub(crate) fn query(&self, py: Python<'_>, bytes: Vec<u8>, discard: bool) -> PyResult<Query> {
        Query::with_pool(
            bytes,
            self.capabilities,
            self.max_send,
            self.max_receive,
            self.result_limit,
            self.native.result_pool.clone(),
            discard,
        )
        .map_err(|e| errors::query(py, e))
    }
    pub(crate) fn initialize(&self, py: Python<'_>) -> PyResult<Option<Operation>> {
        self.check(py)?;
        let Some(initial) = self
            .initial
            .lock()
            .map_err(|poison| {
                drop(poison);
                self.native.retire();
                errors::internal_state(py, "connection initialization ownership is unavailable")
            })?
            .take()
        else {
            return Ok(None);
        };
        let index = initial.index;
        if index == initial.units.len() {
            // Delivery may have been delayed after the last confirmation.
            crate::control::check(py, &initial.budget).inspect_err(|e| {
                errors::note_format(py, e, format_args!("All {index} init_sql units completed before connection delivery failed. Closing the connection does not confirm rollback."));
            })?;
            return Ok(None);
        }
        self.prepare_init(py, initial).map(Some).inspect_err(|e| {
            connection::note_init(py, e, index, false);
        })
    }
    fn prepare_init(&self, py: Python<'_>, initial: Initialization) -> PyResult<Operation> {
        crate::control::check(py, &initial.budget)?;
        let sql = initial
            .units
            .get(initial.index)
            .ok_or_else(|| errors::internal_state(py, "invalid initialization index"))?;
        let context = self.context(py)?.0;
        let mut bytes = Vec::new();
        writer::append(&mut bytes, b"\x03", context.limit).map_err(|e| errors::wire(py, e))?;
        text::sql_utf8(py, sql, &mut bytes, &context, &initial.budget)?;
        let mut confirm = Vec::new();
        writer::append(&mut confirm, initialize::CONFIRM_FACTS_SQL, self.max_send)
            .map_err(|e| errors::wire(py, e))?;
        let (lease, settling) = self.lease(py, Kind::Initialize)?;
        let options = self.runtime(py)?.options;
        let command = Command {
            kind: Kind::Initialize,
            native: self.native.clone(),
            limit: self.max_send,
            lease,
            budget: initial.budget,
            options,
            query: Some(self.query(py, bytes, true)?),
            multi: None,
            probe: None,
            savepoint: None,
            managed_outcome: None,
            warnings: None,
            init: Some(Confirmation {
                query: self.query(py, confirm, false)?,
                index: initial.index,
                units: initial.units,
                next: self.initial.clone(),
            }),
        };
        self.submit(py, command, settling)
    }
    fn submit(
        &self,
        py: Python<'_>,
        command: Command,
        settling: Arc<AtomicBool>,
    ) -> PyResult<Operation> {
        let slot = command.lease.slot();
        Ok(Operation::session(
            self.owner.clone_ref(py),
            Job::Command(crate::py_util::boxed(py, command)?),
            Some(slot),
            settling,
        ))
    }
    pub(crate) fn operation(
        &self,
        py: Python<'_>,
        kind: Kind,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        self.prepare(py, kind, value, None, None)
            .map_err(|e| errors::at(py, e, kind.stage()))
    }
    pub(crate) fn managed_command(
        &self,
        py: Python<'_>,
        kind: Kind,
        outcome: Arc<ControlOutcome>,
        enclosing: &IoBudget,
    ) -> PyResult<Py<PyAny>> {
        self.check(py)?;
        self.prepare(py, kind, py.None().bind(py), Some(outcome), Some(enclosing))
            .map_err(|e| errors::at(py, e, kind.managed_stage()))
    }
    pub(crate) fn prepare(
        &self,
        py: Python<'_>,
        kind: Kind,
        value: &Bound<'_, PyAny>,
        managed_outcome: Option<Arc<ControlOutcome>>,
        enclosing: Option<&IoBudget>,
    ) -> PyResult<Py<PyAny>> {
        let enabled = match kind {
            Kind::SetAutocommit | Kind::SetMultiStatements => config::boolean(value, "enabled")?,
            _ => false,
        };
        let timeout = match kind {
            Kind::SetNetReadTimeout => Some((0, "net_read_timeout")),
            Kind::SetNetWriteTimeout => Some((1, "net_write_timeout")),
            Kind::SetWaitTimeout => Some((2, "wait_timeout")),
            Kind::SetInnodbLockWaitTimeout => Some((3, "innodb_lock_wait_timeout")),
            _ => None,
        };
        let timeout = timeout
            .map(|(index, name)| {
                let value = config::positive_int(value, name)?;
                Ok::<_, PyErr>((index, name, value))
            })
            .transpose()?;
        let started = std::time::Instant::now();
        let name = match kind {
            Kind::CreateSavepoint | Kind::RollbackToSavepoint | Kind::ReleaseSavepoint => {
                Some(connection::savepoint_name(value)?)
            }
            _ => None,
        };
        let runtime = self.runtime(py)?;
        // IoBudget is not Clone. Inherit the pool deadline without imposing
        // operation_timeout. Only return cleanup has directional limits.
        let mut budget = if managed_outcome.is_none() && enclosing.is_some() {
            let t = runtime.timeouts;
            if kind == Kind::Ping {
                IoBudget::new(TimeoutKind::PoolAcquire, None, None, None)
            } else {
                IoBudget::new(TimeoutKind::Connect, None, t.read, t.write)
            }
        } else {
            connection::operation_since(started, runtime.timeouts)
        };
        let options = runtime.options;
        drop(runtime);
        if let Some(total) = enclosing {
            budget
                .cap_total(total)
                .map_err(|e| errors::timeout(py, e))?;
        }

        if name.is_some() {
            crate::control::check(py, &budget)?;
        }
        self.check(py)?;
        if self.native.is_closed() {
            match kind {
                Kind::Ping => return Ok(crate::py_util::bool_obj(py, false)?.into_any().unbind()),
                Kind::Close => return Ok(py.None()),
                _ => return Err(errors::access(py, AccessError::Closed)),
            }
        }
        if kind == Kind::Close {
            self.check_entry(py)?;
            let lease = self
                .native
                .try_close_command()
                .map_err(|e| errors::access(py, e))?;
            if lease.has_owned_response() {
                self.native.retire();
                return Ok(py.None());
            }
        }
        let (lease, settling) = self.lease(py, kind)?;
        let mut savepoint = None;
        let mut probe = if kind == Kind::Begin && managed_outcome.is_some() {
            let status = self.facts(py)?.status;
            match status {
                Some(flags) if flags.contains(StatusFlags::SERVER_STATUS_IN_TRANS) => {
                    return Err(errors::client(
                        py,
                        sqlaero_core::error::ClientErrorCode::SessionState,
                        "Connection already has an active transaction; no BEGIN was sent",
                    ));
                }
                Some(_) => None,
                None => {
                    let mut sql = Vec::new();
                    writer::append(&mut sql, b"\x03SELECT 1", self.max_send)
                        .map_err(|e| errors::wire(py, e))?;
                    Some(self.query(py, sql, true)?)
                }
            }
        } else {
            None
        };
        let mut multi = None;
        let mut request = Vec::new();
        let mut append = |bytes: &[u8]| {
            writer::append(&mut request, bytes, self.max_send).map_err(|e| errors::wire(py, e))
        };
        match kind {
            Kind::Close => (),
            Kind::Ping => append(&[14])?,
            Kind::Begin | Kind::Commit | Kind::Rollback => {
                append(&[3])?;
                append(
                    kind.transaction_sql()
                        .ok_or_else(|| errors::internal_state(py, "invalid transaction command"))?,
                )?;
            }
            Kind::ShowWarnings => append(b"\x03SHOW WARNINGS")?,
            Kind::SetAutocommit => {
                if self
                    .facts(py)?
                    .status
                    .is_some_and(|s| s.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT) == enabled)
                {
                    return Ok(py.None());
                }
                append(if enabled {
                    b"\x03SET SESSION autocommit=1"
                } else {
                    b"\x03SET SESSION autocommit=0"
                })?;
            }
            Kind::SetMultiStatements => {
                crate::control::check(py, &budget)?;
                if self.facts(py)?.multi_statements == Some(enabled) {
                    return Ok(py.None());
                }
                multi = Some(enabled);
                append(&[0x1b, u8::from(!enabled), 0])?;
            }
            Kind::CreateSavepoint | Kind::RollbackToSavepoint | Kind::ReleaseSavepoint => {
                let action = match kind {
                    Kind::CreateSavepoint => command::SavepointAction::Create,
                    Kind::RollbackToSavepoint => command::SavepointAction::Rollback,
                    _ => command::SavepointAction::Release,
                };
                if self.facts(py)?.needs_context() {
                    let name =
                        unicode::snapshot(name.ok_or_else(|| async_rt::internal(py))?, &budget)?;
                    savepoint = Some(PendingSavepoint {
                        name,
                        action,
                        capabilities: self.capabilities,
                        max_receive: self.max_receive,
                        result_limit: self.result_limit,
                    });
                    probe = Some(self.query(
                        py,
                        connection::context_request(py, self.max_send)?,
                        false,
                    )?);
                } else {
                    request = command::savepoint(value, action, &self.context(py)?.0, &budget)?;
                }
            }
            Kind::SetNetReadTimeout
            | Kind::SetNetWriteTimeout
            | Kind::SetWaitTimeout
            | Kind::SetInnodbLockWaitTimeout => {
                let (index, name, value) = timeout.ok_or_else(|| async_rt::internal(py))?;
                let limit = self.max_send;
                connection::check_server_timeout_width(value, name, limit, errors::wire)?;
                let number = errors::SignedInteger::from_python(value)?;
                if let errors::SignedInteger::Small(n) = &number
                    && self.facts(py)?.server_timeouts[index].map(i128::from) == Some(*n)
                {
                    return Ok(py.None());
                }
                let sql = connection::server_timeout_sql(py, number, name, limit, &budget)?;
                append(&[3])?;
                append(&sql)?;
            }
            Kind::Initialize => return Err(errors::internal_state(py, "invalid command")),
        }
        let query = if kind == Kind::Close || savepoint.is_some() {
            None
        } else {
            Some(self.query(py, request, kind != Kind::ShowWarnings)?)
        };
        let command = Command {
            kind,
            native: self.native.clone(),
            limit: self.max_send,
            lease,
            budget,
            query,
            multi,
            options,
            probe,
            savepoint,
            managed_outcome,
            warnings: (kind == Kind::ShowWarnings)
                .then(|| crate::py_util::boxed(py, None))
                .transpose()?,
            init: None,
        };
        Ok(crate::py_util::py_new(py, self.submit(py, command, settling)?)?.into_any())
    }
}

struct PendingSavepoint {
    name: String,
    action: command::SavepointAction,
    capabilities: CapabilityFlags,
    max_receive: usize,
    result_limit: usize,
}

struct Confirmation {
    query: Query,
    index: usize,
    units: Arc<Vec<String>>,
    next: Arc<Mutex<Option<Initialization>>>,
}
pub(crate) struct Command {
    warnings: Option<Box<Option<Response>>>,
    kind: Kind,
    native: Arc<Native>,
    limit: usize,
    lease: OwnedLease,
    budget: IoBudget,
    query: Option<Query>,
    multi: Option<bool>,
    options: Options,
    managed_outcome: Option<Arc<ControlOutcome>>,
    probe: Option<Query>,
    savepoint: Option<PendingSavepoint>,
    init: Option<Confirmation>,
}
impl Command {
    // One Ready represents a single result. Keep the same lease, query and
    // deadline until the protocol confirms the entire command.
    async fn exchange(
        &mut self,
        query: &mut Query,
        gate: &AsyncBlockingGate,
        progress: &mut Progress,
    ) -> Result<Response, Failure> {
        let role = if self.kind == Kind::Initialize {
            CommandRole::UserSql
        } else {
            CommandRole::InternalControl
        };
        progress.codec = if role == CommandRole::InternalControl {
            self.native
                .lock_facts()
                .map_err(QueryError::from)?
                .metadata_codec()
        } else {
            None
        };
        progress.confirmed = None;
        progress.completed_sets = 0;
        loop {
            let response = match self
                .lease
                .query_async(query, &mut self.budget, gate, &[])
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    if query.received_server_err() {
                        connection::record_server_error(&self.native, role);
                        progress.outcome = FailureOutcome::ServerErr;
                    } else {
                        progress.confirmed = query.take_confirmation();
                        progress.outcome =
                            FailureOutcome::classify(&self.native, query, progress.confirmed);
                        progress.executed |= progress.confirmed.is_some();
                    }
                    if let Some(control) = &self.managed_outcome {
                        control
                            .set(progress.outcome)
                            .inspect_err(|_| self.native.retire())
                            .map_err(QueryError::from)?;
                    }
                    return Err(error.into());
                }
            };
            if query.is_finished() {
                if let Some(control) = &self.managed_outcome {
                    control
                        .set(FailureOutcome::Confirmed)
                        .inspect_err(|_| self.native.retire())
                        .map_err(QueryError::from)?;
                }
                progress.confirmed = Some(CommandConfirmation::from_response(&response));
                progress.outcome = FailureOutcome::Confirmed;
                progress.executed = true;
            } else {
                progress.outcome = FailureOutcome::AwaitingResponse;
            }
            let reference = {
                let mut facts = self.native.lock_facts().map_err(QueryError::from)?;
                let reference =
                    connection::apply_completion(&mut facts, response.completion(), self.limit)
                        .map_err(QueryError::from)?;
                if query.is_finished()
                    && let Some(enabled) = self.multi
                {
                    facts.multi_statements = Some(enabled);
                }
                reference
            };
            if let Some(context) = reference {
                self.native
                    .remember_context(context)
                    .map_err(|_| QueryError::from(WireError::Poisoned))?;
            }
            if query.is_finished() {
                return Ok(response);
            }
            progress.completed_sets += 1;
        }
    }

    async fn run(
        mut self,
        gate: &AsyncBlockingGate,
        progress: &mut Progress,
    ) -> Result<Delivery, Failure> {
        if self.kind == Kind::Close {
            self.lease.close_async(&mut self.budget).await?;
            return Ok(Delivery::Done);
        }
        while self.lease.release_async(&mut self.budget).await?.is_some() {}
        if let Some(mut probe) = self.probe.take() {
            let control = self.managed_outcome.take();
            let result = self.exchange(&mut probe, gate, progress).await;
            self.managed_outcome = control;
            progress.outcome = FailureOutcome::NotSent;
            progress.confirmed = None;
            progress.executed = false;
            let response = match result {
                Ok(response) => response,
                Err(error) => {
                    if probe.received_server_err() {
                        let _ = self.lease.finish();
                    }
                    return Err(error);
                }
            };
            if let Some(pending) = self.savepoint.take() {
                let Response::Rows(rows) = response else {
                    return Err(
                        QueryError::from(WireError::Malformed("Missing context result")).into(),
                    );
                };
                let context = {
                    let mut facts = self.native.lock_facts().map_err(QueryError::from)?;
                    facts.confirm_context(&rows).map_err(QueryError::from)?;
                    facts
                        .execution_context(self.limit)
                        .map_err(Failure::Context)?
                };
                self.native
                    .remember_context(context)
                    .map_err(|_| QueryError::from(WireError::Poisoned))?;
                self.lease.stage_next_command()?;
                let prefix = match pending.action {
                    command::SavepointAction::Create => b"\x03SAVEPOINT ".as_slice(),
                    command::SavepointAction::Rollback => b"\x03ROLLBACK TO SAVEPOINT ",
                    command::SavepointAction::Release => b"\x03RELEASE SAVEPOINT ",
                };
                let mut request = Vec::new();
                let binding = context.binding;
                writer::append(&mut request, prefix, binding.limit).map_err(QueryError::from)?;
                binding
                    .codec
                    .identifier(&pending.name, &mut request, binding.limit)
                    .map_err(|error| {
                        Failure::SavepointEncoding(pending.name, binding.codec.name(), error)
                    })?;
                self.query = Some(Query::with_pool(
                    request,
                    pending.capabilities,
                    self.limit,
                    pending.max_receive,
                    pending.result_limit,
                    self.native.result_pool.clone(),
                    true,
                )?);
            } else {
                let status = self.native.lock_facts().map_err(QueryError::from)?.status;
                if status.is_none_or(|flags| flags.contains(StatusFlags::SERVER_STATUS_IN_TRANS)) {
                    self.lease.finish()?;
                    return Err(Failure::ActiveTransaction);
                }
                self.lease.stage_next_command()?;
            }
        }
        let mut query = self.query.take().ok_or(Failure::Inactive)?;
        if self.kind == Kind::Rollback
            && let Some(control) = &self.managed_outcome
        {
            self.lease.observe_target(control.rollback_sent.clone())?;
        }
        let response = match self.exchange(&mut query, gate, progress).await {
            Ok(response) => response,
            Err(error) => {
                if query.received_server_err() {
                    // Preserve the original server error even if settlement fails.
                    let _ = self.lease.finish();
                }
                return Err(error);
            }
        };
        if let Some(mut init) = self.init.take() {
            let result = self.exchange(&mut init.query, gate, progress).await?;
            let Response::Rows(rows) = result else {
                return Err(Failure::Setup(InitializeError::Confirmation(
                    "session state confirmation returned no row result",
                )));
            };
            let context = {
                let mut facts = self.native.lock_facts().map_err(QueryError::from)?;
                let tracked = facts
                    .confirm_initialization(&rows)
                    .map_err(QueryError::from)?;
                if init.index + 1 == init.units.len() {
                    if !tracked || !facts.utc_confirmed() {
                        return Err(Failure::Setup(InitializeError::Confirmation(
                            "init_sql session tracking and UTC",
                        )));
                    }
                    facts.confirm_delivery().map_err(QueryError::from)?;
                }
                facts
                    .execution_context(self.limit)
                    .map_err(Failure::Context)?
            };
            self.native
                .remember_context(context)
                .map_err(|_| QueryError::from(WireError::Poisoned))?;
            self.lease.finish()?;
            *init.next.lock().map_err(|_| {
                self.native.retire();
                QueryError::from(WireError::Poisoned)
            })? = Some(Initialization {
                units: init.units,
                index: init.index + 1,
                budget: self.budget,
            });
            return Ok(Delivery::Done);
        }
        self.lease.finish()?;
        Ok(match self.kind {
            Kind::Ping => Delivery::Alive(true),
            Kind::ShowWarnings => {
                let mut output = self.warnings.ok_or(Failure::Inactive)?;
                *output = Some(response);
                Delivery::Warnings(output, self.options, self.budget)
            }
            _ => Delivery::Done,
        })
    }
}

pub(crate) fn selection(
    conn: &Bound<'_, AsyncConnection>,
    cursor: Option<&Bound<'_, PyAny>>,
    streaming: Option<&Bound<'_, PyAny>>,
    prepared: config::Argument<'_>,
) -> PyResult<crate::async_cursor::Selection> {
    // Selection::parse checks open first. Validate its fixed arguments on the
    // rejected path too, without duplicating provider detection on success.
    if conn.get().native.is_closed() || conn.get().inherited() {
        ConnectionState::selector(conn.py(), cursor, streaming)?;
        if let Some(value) = &prepared.0 {
            config::boolean(value, "prepared")?;
        }
    }
    crate::async_cursor::Selection::parse(conn, cursor, streaming, prepared)
}

// PyO3 collects the local API and the asynchronous methods in one impl.
macro_rules! async_methods {
    ($api:ident, $($options:tt)*) => {
        $api!(AsyncConnection, {

            /// Create a local asynchronous cursor without acquiring the wire.
            #[pyo3(signature=(cursor=None,*,streaming=None,prepared=Argument::default()),text_signature="($self, cursor=None, *, streaming=None, prepared=False)")]
            fn cursor(slf:&Bound<'_,Self>,cursor:Option<&Bound<'_,PyAny>>,streaming:Option<&Bound<'_,PyAny>>,prepared:Argument<'_>)->PyResult<Py<PyAny>> {
                crate::async_connection::selection(slf,cursor,streaming,prepared)?.create(slf,false)
            }
            /// Create a single-use managed asynchronous transaction.
            #[pyo3(signature=(cursor=None,*,streaming=None,prepared=Argument::default()),text_signature="($self, cursor=None, *, streaming=None, prepared=False)")]
            fn transaction(slf:&Bound<'_,Self>,cursor:Option<&Bound<'_,PyAny>>,streaming:Option<&Bound<'_,PyAny>>,prepared:Argument<'_>)->PyResult<crate::async_transaction::Transaction> {
                let selection=crate::async_connection::selection(slf,cursor,streaming,prepared)
                    .map_err(|error| errors::at(slf.py(),error,"transaction.enter"))?;
                Ok(crate::async_transaction::Transaction::new(slf.clone().unbind(),Some(selection)))
            }
            /// Enter the connection context on its owning loop.
            fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                crate::async_connection::enter(slf)
            }
            /// Close or return the connection and preserve the primary exception.
            #[pyo3(signature = (typ, value, traceback, /))]
            fn __aexit__<'py>(slf: &Bound<'py, Self>, typ: &Bound<'py, PyAny>, value: &Bound<'py, PyAny>, traceback: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                let _ = (typ, traceback);
                crate::async_connection::exit(slf,value)
            }
            #[cfg(feature = "internal-probes")]
            fn _abandon(&self, cancelled: bool) {
                self.abandon(cancelled);
            }
            #[cfg(any(test, feature = "internal-probes"))]
            fn _retire(&self) {
                self.retire();
            }
            #[cfg(test)]
            fn _pool_return(&self, py: Python<'_>, cancelled: bool) -> PyResult<Option<crate::async_pool::Cleanup>> {
                self.pool_return(py, cancelled, false)
            }
            #[cfg(test)]
            fn _ping_operation(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
                self.operation(py, crate::async_connection::Kind::Ping, py.None().bind(py))
            }
            fn __repr__(&self) -> &'static str {
                if self.native.is_closed() { "AsyncConnection(closed=True)" } else { "AsyncConnection(closed=False)" }
            }
            fn __traverse__(&self, visit: pyo3::class::PyVisit<'_>) -> Result<(), pyo3::class::PyTraverseError> {
                visit.call(&self.owner)?;
                self.traverse(visit)
            }
            fn __clear__(&self) {
                self.retire();
                self.leak();
            }
            /// Return a pooled session or close the connection on its owning event loop.
            fn close<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf,crate::async_connection::Kind::Close,None)
            }
            /// Await the MySQL begin operation on the owning event loop.
            fn begin<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::Begin, None)
            }
            /// Await the MySQL commit operation on the owning event loop.
            fn commit<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::Commit, None)
            }
            /// Await the MySQL rollback operation on the owning event loop.
            fn rollback<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::Rollback, None)
            }
            /// Await the MySQL set autocommit operation on the owning event loop.
            fn set_autocommit<'py>(slf: &Bound<'py, Self>, enabled: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::SetAutocommit, Some(enabled))
            }
            /// Await the MySQL create savepoint operation on the owning event loop.
            fn create_savepoint<'py>(slf: &Bound<'py, Self>, name: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::CreateSavepoint, Some(name))
            }
            /// Await the MySQL rollback to savepoint operation on the owning event loop.
            fn rollback_to_savepoint<'py>(slf: &Bound<'py, Self>, name: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::RollbackToSavepoint, Some(name))
            }
            /// Await the MySQL release savepoint operation on the owning event loop.
            fn release_savepoint<'py>(slf: &Bound<'py, Self>, name: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::ReleaseSavepoint, Some(name))
            }
            /// Await the MySQL show warnings operation on the owning event loop.
            fn show_warnings<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::ShowWarnings, None)
            }
            /// Ping the server on the owning event loop without reconnecting.
            fn ping<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::Ping, None)
            }
            /// Await the MySQL set multi statements operation on the owning event loop.
            fn set_multi_statements<'py>(slf: &Bound<'py, Self>, enabled: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::SetMultiStatements, Some(enabled))
            }
            /// Await the MySQL set net read timeout operation on the owning event loop.
            fn set_net_read_timeout<'py>(slf: &Bound<'py, Self>, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::SetNetReadTimeout, Some(value))
            }
            /// Await the MySQL set net write timeout operation on the owning event loop.
            fn set_net_write_timeout<'py>(slf: &Bound<'py, Self>, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::SetNetWriteTimeout, Some(value))
            }
            /// Await the MySQL set wait timeout operation on the owning event loop.
            fn set_wait_timeout<'py>(slf: &Bound<'py, Self>, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::SetWaitTimeout, Some(value))
            }
            /// Await the MySQL set innodb lock wait timeout operation on the owning event loop.
            fn set_innodb_lock_wait_timeout<'py>(slf: &Bound<'py, Self>, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
                Self::coroutine(slf, crate::async_connection::Kind::SetInnodbLockWaitTimeout, Some(value))
            }

        }, $($options)*);
    }
}
pub(crate) use async_methods;

#[cfg(test)]
#[test]
fn handoff_sizes() {
    eprintln!(
        "Reply {} Ready {} Response {} Delivery {}",
        size_of::<crate::async_cursor::Reply>(),
        size_of::<initialize::Ready>(),
        size_of::<Response>(),
        size_of::<Delivery>()
    );
}

#[derive(Clone, Copy)]
enum Phase {
    Dial,
    Connected,
    Initialize,
    Enter,
    Exit,
    Command(Kind),
    IdleQuit,
    Reply,
    Closing,
}
struct ConnectionFlow {
    settlement: Option<std::sync::Weak<dyn async_bridge::Settlement>>,
    owner: Py<PyAny>,
    phase: Phase,
    value: Option<Py<PyAny>>,
}
async_bridge::stepper!(ConnectionStep, ConnectionFlow, owner, value);

pub(crate) fn pooled_close<'py>(
    owner: &Bound<'py, AsyncConnection>,
    primary: Option<&Py<PyAny>>,
    scoped: bool,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let pooled = owner
        .get()
        .checkout()
        .lock()
        .map_err(|poison| {
            drop(poison);
            owner.get().retire();
            owner.get().abandon(false);
            errors::internal_state(owner.py(), "async checkout is poisoned")
        })?
        .is_some();
    if !pooled {
        return Ok(None);
    }
    async_pool::return_connection(
        owner,
        primary.map(|v| v.clone_ref(owner.py())),
        scoped,
        false,
    )
    .map(Some)
}

pub(crate) fn exit<'py>(
    conn: &Bound<'py, AsyncConnection>,
    value: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    ConnectionFlow::start(conn, Phase::Exit, Some(value))
}
pub(crate) fn initialize<'py>(
    conn: &Bound<'py, AsyncConnection>,
    ticket: std::sync::Weak<dyn async_bridge::Settlement>,
) -> PyResult<Bound<'py, PyAny>> {
    ConnectionFlow {
        settlement: Some(ticket),
        owner: conn.clone().into_any().unbind(),
        phase: Phase::Initialize,
        value: None,
    }
    .drive(conn.py())
}
/// Stage an idle connection for concurrent close without creating a coroutine.
pub(crate) fn close_step<'py>(conn: &Bound<'py, AsyncConnection>) -> PyResult<Bound<'py, PyAny>> {
    ConnectionFlow {
        settlement: None,
        owner: conn.clone().into_any().unbind(),
        phase: Phase::IdleQuit,
        value: None,
    }
    .into_step(conn.py())
}

impl ConnectionFlow {
    fn start<'py>(
        conn: &Bound<'py, AsyncConnection>,
        phase: Phase,
        value: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self {
            settlement: None,
            owner: conn.clone().into_any().unbind(),
            phase,
            value: value.filter(|v| !v.is_none()).map(|v| v.clone().unbind()),
        }
        .drive(conn.py())
        .inspect_err(|_| {
            if matches!(phase, Phase::Exit) && conn.get().check(conn.py()).is_ok() {
                conn.get().abandon(false);
            }
        })
    }
    fn advance(&mut self, py: Python<'_>, reply: &Bound<'_, PyAny>, error: Option<PyErr>) -> Step {
        if matches!(self.phase, Phase::Dial) {
            let op = self.owner.cast_bound::<Factory>(py)?.get().start(py)?;
            self.phase = Phase::Connected;
            return Ok((false, crate::py_util::py_new(py, op)?.into_any()));
        }
        if matches!(self.phase, Phase::Connected) {
            if let Some(error) = error {
                return Err(error);
            }
            self.owner = reply.clone().unbind();
            self.phase = Phase::Initialize;
            return self.advance(py, reply, None);
        }
        let owner = self.owner.cast_bound::<AsyncConnection>(py)?;
        let conn = owner.get();
        let result = (|| {
            if let Some(error) = error {
                return Err(error);
            }
            match self.phase {
                Phase::Initialize => {
                    if let Some(op) = conn
                        .initialize(py)
                        .map_err(|e| errors::at(py, e, "connect"))?
                    {
                        if let Some(ticket) = &self.settlement {
                            op.on_abandon(ticket.clone());
                        }
                        return Ok((false, crate::py_util::py_new(py, op)?.into_any()));
                    }
                    Ok((true, self.owner.clone_ref(py)))
                }
                Phase::Enter => {
                    conn.check(py)?;
                    conn.open(py)?;
                    Ok((true, self.owner.clone_ref(py)))
                }
                Phase::Command(_) | Phase::Exit | Phase::IdleQuit => {
                    let idle = matches!(self.phase, Phase::IdleQuit);
                    let exiting = matches!(self.phase, Phase::Exit);
                    let kind = if let Phase::Command(kind) = self.phase {
                        kind
                    } else {
                        Kind::Close
                    };
                    if kind == Kind::Close {
                        conn.check(py)?;
                        if exiting {
                            self.phase = Phase::Closing;
                        }
                        if let Some(work) = pooled_close(owner, self.value.as_ref(), exiting)? {
                            if !exiting {
                                self.phase = Phase::Reply;
                            }
                            return async_bridge::wait(work);
                        }
                        if exiting
                            && self
                                .value
                                .as_ref()
                                .is_some_and(|v| async_bridge::cancelled(v.bind(py)))
                        {
                            conn.retire();
                            return Ok((true, py.None()));
                        }
                    }
                    self.phase = if exiting {
                        Phase::Closing
                    } else {
                        Phase::Reply
                    };
                    let op = conn.operation(
                        py,
                        kind,
                        self.value.as_ref().unwrap_or(&py.None()).bind(py),
                    )?;
                    if idle && let Ok(operation) = op.cast_bound::<Operation>(py) {
                        operation.get().pool_maintenance();
                    }
                    Ok((!op.bind(py).is_instance_of::<Operation>(), op))
                }
                Phase::Reply | Phase::Closing => Ok((true, reply.clone().unbind())),
                _ => Err(errors::internal_state(py, "Invalid connection phase")),
            }
        })();
        match result {
            Err(error) if matches!(self.phase, Phase::Initialize) => {
                conn.retire();
                Err(error)
            }
            Err(error) if matches!(self.phase, Phase::Closing) => {
                let cancelled = async_bridge::cancelled(error.value(py).as_any());
                conn.abandon(cancelled);
                if cancelled {
                    conn.retire();
                } else if let Some(primary) = &self.value
                    && error.is_instance_of::<pyo3::exceptions::PyException>(py)
                {
                    errors::additional_checked(
                        py,
                        &PyErr::from_value(primary.bind(py).clone()),
                        error,
                        "connection.close",
                    )?;
                    return Ok((true, py.None()));
                }
                Err(error)
            }
            result => result,
        }
    }
}
pub(crate) fn enter<'py>(conn: &Bound<'py, AsyncConnection>) -> PyResult<Bound<'py, PyAny>> {
    ConnectionFlow::start(conn, Phase::Enter, None)
}
