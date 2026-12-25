//! Public connection ownership over the shared native protocol and session facts.

use crate::{
    config::{self, Argument},
    connect_options::{ConnectOptions, ParseMode, RawConnectArgs, copy_timeout},
    cursor::Cursor,
    errors,
    input::ScalarTypes,
    target::mysql::{command, text},
};
use pyo3::exceptions::{PyMemoryError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::PyTuple;
use sqlaero_core::{
    bind::{Context, writer},
    charset::output::OutputCodec,
    config::connect::ClientTimeouts,
    error::ClientErrorCode,
    result::{
        decode::Options,
        text::{Response, ResultError},
    },
    session::{
        connect::{ConnectParams, Endpoint, Establish},
        initialize::{Initialize, Options as InitOptions, ServerTimeout, TimeoutWriter},
        query::{CommandConfirmation, Managed, Query, QueryError, RequestProgress},
        shared::{Close as NativeClose, CloseError, CommandLease, Connection as NativeConnection},
        state::Facts,
    },
    transport::{
        channel::ControlStep,
        deadline::{IoBudget, TimeoutKind},
    },
};
use std::{
    num::NonZeroU128,
    sync::{Arc, Mutex, MutexGuard, OnceLock, atomic::AtomicBool},
    time::Instant,
};
use zeroize::Zeroizing;

// Preserve validation precedence: check the input before acquiring a command,
// then use the negotiated limit before materializing any integer digits.
pub(crate) fn parse_server_timeout<T>(
    value: &Bound<'_, PyAny>,
    name: &str,
    limit: impl FnOnce() -> PyResult<(usize, T)>,
) -> PyResult<(errors::SignedInteger, usize, T)> {
    let value = config::positive_int(value, name)?.as_any();
    let (limit, owner) = limit()?;
    let width = errors::integer_bit_length(value)?.extract::<usize>()?;
    let prefix = b"SET SESSION ".len() + name.len() + 2; // '=' and COM_QUERY
    ServerTimeout::check_width(width, prefix, limit)
        .map_err(|error| errors::wire(value.py(), error))?;
    Ok((errors::SignedInteger::from_python(value)?, limit, owner))
}

pub(crate) fn server_timeout_magnitude(
    py: Python<'_>,
    value: errors::SignedInteger,
) -> PyResult<ServerTimeout> {
    match value {
        errors::SignedInteger::Small(value) => u128::try_from(value)
            .ok()
            .and_then(NonZeroU128::new)
            .map(ServerTimeout::new),
        errors::SignedInteger::Large {
            negative: false,
            digits,
        } => {
            return ServerTimeout::from_words(digits).map_err(|error| errors::wire(py, error));
        }
        errors::SignedInteger::Large { negative: true, .. } => None,
    }
    .ok_or_else(|| errors::internal_state(py, "server timeout magnitude must be positive"))
}

pub(crate) fn server_timeout_sql(
    py: Python<'_>,
    number: errors::SignedInteger,
    name: &str,
    limit: usize,
    budget: &IoBudget,
) -> PyResult<Vec<u8>> {
    let value = server_timeout_magnitude(py, number)?;
    let mut sql = Vec::new();
    writer::append(&mut sql, b"SET SESSION ", limit).map_err(|error| errors::wire(py, error))?;
    writer::append(&mut sql, name.as_bytes(), limit).map_err(|error| errors::wire(py, error))?;
    writer::append(&mut sql, b"=", limit).map_err(|error| errors::wire(py, error))?;
    let mut writer =
        TimeoutWriter::new(sql, value, limit).map_err(|error| errors::wire(py, error))?;
    crate::control::check(py, budget)?;
    loop {
        let step = py
            .detach(|| writer.step())
            .map_err(|error| errors::wire(py, error))?;
        crate::control::check(py, budget)?;
        match step {
            ControlStep::Ready(sql) => {
                return Ok(sql);
            }
            ControlStep::Control => (),
        }
    }
}

pub(crate) fn apply_completion(
    facts: &mut Facts,
    completion: &sqlaero_core::protocol::OkPacket<'_>,
    max_send: usize,
) -> Result<
    Option<sqlaero_core::session::state::ExecutionContext>,
    sqlaero_core::protocol::framing::WireError,
> {
    let result = facts.apply(completion);
    if result.is_err() {
        // The terminator's status is valid, but partially decoded
        // SESSION_TRACK values must never remain a mixed snapshot.
        facts.invalidate_settings();
        facts.database = None;
    }
    // Ordinary responses do not change input/metadata policy.
    // Rebuild the historical reference only for tracked changes;
    // explicit context confirmation also publishes its own result.
    result.map(|()| {
        completion
            .status_flags()
            .contains(sqlaero_core::protocol::StatusFlags::SERVER_SESSION_STATE_CHANGED)
            .then(|| facts.execution_context(max_send).ok())
            .flatten()
    })
}

pub(crate) fn context_request(py: Python<'_>, limit: usize) -> PyResult<Vec<u8>> {
    let mut request = Vec::new();
    writer::append(
            &mut request,
            b"\x03SELECT @@SESSION.character_set_client,@@SESSION.character_set_connection,@@SESSION.character_set_results,@@SESSION.collation_connection,@@SESSION.sql_mode,@@SESSION.time_zone",
            limit,
        )
        .map_err(|error| errors::wire(py, error))?;
    Ok(request)
}

fn close_error(py: Python<'_>, error: CloseError) -> PyErr {
    match error {
        CloseError::Access(error) => errors::access(py, error),
        CloseError::Wire(error) => errors::wire(py, error),
        CloseError::Channel(error) => errors::channel(py, error),
    }
}

pub(crate) struct Runtime {
    pub(crate) timeouts: ClientTimeouts,
    pub(crate) options: Options,
}
/// Facts for one concrete internal command, not a guess from transaction flags.
#[derive(Default)]
pub(crate) struct ControlAttempt {
    pub(crate) outcome: FailureOutcome,
}
impl ControlAttempt {
    pub(crate) fn started(&self) -> bool {
        !matches!(self.outcome, FailureOutcome::NotSent)
    }
    pub(crate) fn confirmed(&self) -> bool {
        matches!(self.outcome, FailureOutcome::Confirmed)
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandRole {
    UserSql,
    InternalControl,
}
/// The two real receiver deliveries share exactly one host-error, state and
/// acknowledgement path. A header or row batch carries no completion claim.
trait Received {
    fn completion(&self) -> Option<&sqlaero_core::protocol::OkPacket<'static>>;
    /// A parsed public no-row set is separate from whole-command completion.
    /// The latter still comes only from Query's actual framing/ACK facts.
    fn command_set_confirmation(&self) -> Option<CommandConfirmation> {
        None
    }
}
impl Received for Response {
    fn completion(&self) -> Option<&sqlaero_core::protocol::OkPacket<'static>> {
        Some(Response::completion(self))
    }
    fn command_set_confirmation(&self) -> Option<CommandConfirmation> {
        matches!(self, Self::Command(_)).then(|| CommandConfirmation::from_response(self))
    }
}
impl Received for sqlaero_core::result::text::StreamEvent {
    fn completion(&self) -> Option<&sqlaero_core::protocol::OkPacket<'static>> {
        match self {
            Self::End { completion, .. } => Some(completion),
            _ => None,
        }
    }
    fn command_set_confirmation(&self) -> Option<CommandConfirmation> {
        match self {
            Self::End {
                completion,
                total_rows: None,
                ..
            } => Some(CommandConfirmation::from_completion(completion, None)),
            _ => None,
        }
    }
}
impl<T: Received> Received for Option<T> {
    fn completion(&self) -> Option<&sqlaero_core::protocol::OkPacket<'static>> {
        self.as_ref().and_then(Received::completion)
    }
    fn command_set_confirmation(&self) -> Option<CommandConfirmation> {
        self.as_ref().and_then(Received::command_set_confirmation)
    }
}
impl<T: Received> Received for Managed<T> {
    fn completion(&self) -> Option<&sqlaero_core::protocol::OkPacket<'static>> {
        match self {
            Self::Public(response) => response.completion(),
            Self::InternalOutput { completion, .. } => Some(completion),
        }
    }
    fn command_set_confirmation(&self) -> Option<CommandConfirmation> {
        match self {
            Self::Public(response) => response.command_set_confirmation(),
            Self::InternalOutput { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum FailureOutcome {
    #[default]
    NotSent,
    Sending,
    AwaitingResponse,
    ServerErr,
    Confirmed,
    Paused(ResourcePause),
}
pub(crate) fn record_server_error(native: &NativeConnection, role: CommandRole) {
    if let Ok(mut facts) = native.facts.lock() {
        facts.invalidate_status();
        if role == CommandRole::UserSql {
            // ERR carries no tracked variable changes.
            // Arbitrary SQL/triggers may already have
            // applied settings before this error.
            facts.invalidate_settings();
            facts.database = None;
        }
    }
}
pub(crate) fn note_init(py: Python<'_>, primary: &PyErr, index: usize, executed: bool) {
    errors::note_format(
        py,
        primary,
        format_args!(
            "while processing init_sql[{index}]; {index} earlier SQL units completed; current SQL unit execution confirmed={executed}. Later initialization units were not sent. Closing the failed connection does not confirm rollback or undo committed effects."
        ),
    );
}
impl FailureOutcome {
    pub(crate) fn classify(
        native: &NativeConnection,
        job: &Query,
        confirmed: Option<CommandConfirmation>,
    ) -> Self {
        let progress = job.progress();
        if let Some(confirmation) = confirmed {
            if let Ok(mut facts) = native.facts.lock() {
                facts.invalidate_settings();
                facts.database = None;
                facts.status = Some(confirmation.status());
            }
            FailureOutcome::Confirmed
        } else {
            if progress != RequestProgress::NotSent
                && let Ok(mut facts) = native.facts.lock()
            {
                facts.invalidate_unconfirmed();
            }
            if job.received_server_err() {
                FailureOutcome::ServerErr
            } else {
                match progress {
                    RequestProgress::NotSent => FailureOutcome::NotSent,
                    RequestProgress::Sending => FailureOutcome::Sending,
                    RequestProgress::AwaitingResponse => FailureOutcome::AwaitingResponse,
                }
            }
        }
    }
    pub(crate) fn note_transaction(self, py: Python<'_>, error: &PyErr, sql: &[u8]) {
        if self.unknown() {
            // These are this library's fixed controls, not a parser or
            // inference over arbitrary user SQL.
            let action = match sql {
                b"COMMIT AND NO CHAIN NO RELEASE" => Some("COMMIT"),
                b"ROLLBACK AND NO CHAIN NO RELEASE" => Some("ROLLBACK"),
                b"START TRANSACTION" => Some("BEGIN"),
                _ => None,
            };
            if let Some(action) = action {
                errors::note_format(
                    py,
                    error,
                    format_args!(
                        "{action} outcome is unknown; no complete confirmation was received. The action was not replayed and must not be assumed unexecuted."
                    ),
                );
            }
        }
    }

    pub(crate) fn unknown(self) -> bool {
        matches!(self, Self::Sending | Self::AwaitingResponse)
    }
    pub(crate) fn diagnostic(self) -> &'static str {
        match self {
            Self::NotSent => "The current request was not sent.",
            Self::Sending => {
                "Sending of the current request began, but no complete response was received; its execution outcome is unknown. Entered sending does not prove server receipt or nonexecution. No replay was sent."
            }
            Self::AwaitingResponse => {
                "The current request was fully sent, but no complete server response was received; its execution outcome is unknown. This does not mean it was not executed. No replay was sent."
            }
            Self::ServerErr => {
                "A complete server ERR was received for the current request; it does not prove zero side effects or a transaction rollback."
            }
            Self::Confirmed => {
                "The final server response was fully confirmed before the later local failure; execution is not unknown. Command confirmation alone does not imply transaction commit."
            }
            Self::Paused(_) => {
                "The current request was sent and its incomplete response is retained at a verified native resource boundary. This is not a full-command or commit confirmation. No request was replayed."
            }
        }
    }
}
/// Keep handler exceptions distinct until the owner decides whether a
/// failed maintenance operation is recoverable. Python exception types and
/// codes alone cannot identify a user signal handler.
#[derive(Debug)]
pub(crate) enum OpError {
    Signal(PyErr),
    Failure(PyErr),
}
impl OpError {
    pub(crate) fn check(py: Python<'_>, budget: &IoBudget) -> Result<(), Self> {
        py.check_signals().map_err(Self::Signal)?;
        budget
            .check()
            .map_err(|kind| Self::Failure(errors::timeout(py, kind)))
    }
    pub(crate) fn at(self, py: Python<'_>, stage: &'static str) -> Self {
        match self {
            Self::Signal(error) => Self::Signal(errors::at(py, error, stage)),
            Self::Failure(error) => Self::Failure(errors::at(py, error, stage)),
        }
    }
    pub(crate) fn error(&self) -> &PyErr {
        match self {
            Self::Signal(error) | Self::Failure(error) => error,
        }
    }
}
impl From<PyErr> for OpError {
    fn from(error: PyErr) -> Self {
        Self::Failure(error)
    }
}
impl From<OpError> for PyErr {
    fn from(error: OpError) -> Self {
        match error {
            OpError::Signal(error) | OpError::Failure(error) => error,
        }
    }
}
impl From<DriveFailure> for OpError {
    fn from(failure: DriveFailure) -> Self {
        if failure.signal {
            Self::Signal(failure.error)
        } else {
            Self::Failure(failure.error)
        }
    }
}

// The text encoder accepts a Python-result checkpoint. Retain the source
// alongside that borrowed interface for this one initialization unit.
struct InitCheckpoint<'a> {
    budget: &'a IoBudget,
    interrupted: std::cell::Cell<bool>,
}
impl crate::control::Checkpoint for InitCheckpoint<'_> {
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        OpError::check(py, self.budget).map_err(|error| {
            self.interrupted.set(matches!(error, OpError::Signal(_)));
            error.into()
        })
    }
}

/// A real native availability failure is distinguished from an original
/// Python exception, even if a signal handler raises the same exception class.
pub(crate) struct DriveFailure {
    signal: bool,
    error: PyErr,
    unavailable: bool,
    confirmation: Option<CommandConfirmation>,
    outcome: FailureOutcome,
}

/// Only a typed, complete-message preflight pause can retain the response.
/// These categories preserve the common resource error mapping at the host.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResourcePause {
    Deferred,
    Result,
    Total,
    Allocation,
}
impl ResourcePause {
    pub(crate) fn from_memory(error: &sqlaero_core::memory::MemoryError) -> Self {
        match error {
            sqlaero_core::memory::MemoryError::Result { .. } => Self::Result,
            sqlaero_core::memory::MemoryError::Total { .. } => Self::Total,
            sqlaero_core::memory::MemoryError::Allocation(_) => Self::Allocation,
        }
    }
}
impl DriveFailure {
    /// One cold host boundary for native LOCAL facts, including an original
    /// Python control exception rather than only typed upload I/O failures.
    fn with_local(self, py: Python<'_>, job: &Query) -> Self {
        crate::local::failure(py, job, &self.error);
        self
    }
    /// A complete ERR/ACK or a request which never entered sending needs no
    /// unread-response retirement merely because a host call returned error.
    pub(crate) fn synchronized(&self) -> bool {
        matches!(
            self.outcome,
            FailureOutcome::NotSent | FailureOutcome::ServerErr | FailureOutcome::Confirmed
        )
    }
    fn new(
        py: Python<'_>,
        error: PyErr,
        outcome: FailureOutcome,
        unavailable: bool,
        confirmed: Option<CommandConfirmation>,
    ) -> Self {
        errors::note(py, &error, outcome.diagnostic());
        Self {
            error,
            unavailable,
            confirmation: confirmed,
            signal: false,
            outcome,
        }
    }
    pub(crate) fn resource_pause(&self) -> Option<ResourcePause> {
        match self.outcome {
            FailureOutcome::Paused(kind) => Some(kind),
            _ => None,
        }
    }
    fn with_command_set_confirmation(mut self, value: Option<CommandConfirmation>) -> Self {
        // Ready publication failures carry either the stronger whole-command
        // confirmation or this parsed no-row set. They never need two copies.
        self.confirmation = self.confirmation.or(value);
        self
    }
    pub(crate) fn command_set_confirmation(&self) -> Option<CommandConfirmation> {
        self.confirmation.filter(|value| !value.has_rows())
    }
    pub(crate) fn confirmation(&self) -> Option<CommandConfirmation> {
        if matches!(self.outcome, FailureOutcome::Confirmed) {
            self.confirmation
        } else {
            None
        }
    }
    fn is_unavailable(&self, py: Python<'_>) -> bool {
        self.unavailable && !self.error.is_instance_of::<PyMemoryError>(py)
    }
    pub(crate) fn record_prefix(
        self,
        py: Python<'_>,
        prefix: &mut sqlaero_core::session::query::ConfirmedPrefix,
        rows: std::ops::Range<usize>,
        first: Option<CommandConfirmation>,
    ) -> PyErr {
        if let Some(confirmed) = self.confirmation()
            && let Err(error) = prefix.record_confirmation(rows.clone(), first.unwrap_or(confirmed))
        {
            errors::note_format(
                py,
                &self.error,
                format_args!(
                    "A complete response was received, but cumulative prefix recording failed: {error}"
                ),
            );
        }
        errors::note_format(
            py,
            &self.error,
            format_args!(
                "The current source rows {}..{} belong to this request; any subsequent source rows were not attempted.",
                rows.start, rows.end
            ),
        );
        self.error
    }
}
impl From<DriveFailure> for PyErr {
    fn from(failure: DriveFailure) -> Self {
        failure.error
    }
}
pub(crate) fn unavailable(error: &QueryError) -> bool {
    use sqlaero_core::{
        protocol::framing::WireError,
        transport::{channel::ChannelError, socket::TransportError},
    };
    use std::io::ErrorKind;
    match error {
        QueryError::Channel(
            ChannelError::Timeout(_) | ChannelError::Transport(TransportError::Timeout(_)),
        ) => true,
        QueryError::Wire(WireError::Io(error))
        | QueryError::Result(ResultError::Wire(WireError::Io(error)))
        | QueryError::Channel(
            ChannelError::Wire(WireError::Io(error))
            | ChannelError::Transport(TransportError::Io(error)),
        ) => matches!(
            error.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
                | ErrorKind::BrokenPipe
                | ErrorKind::WriteZero
                | ErrorKind::TimedOut
        ),
        _ => false,
    }
}
/// Fully initialized synchronous MySQL connection. Commands share one native
/// wire owner; buffered Cursor reads retain independent local ownership.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Connection {
    pub(crate) checkout: Mutex<Option<crate::pool::Checkout>>,
    state: ConnectionState,
}
impl std::ops::Deref for Connection {
    type Target = ConnectionState;
    fn deref(&self) -> &ConnectionState {
        &self.state
    }
}

pub(crate) struct ConnectionState {
    origin_pid: u32,
    pub(crate) scheduled: AtomicBool,
    pub(crate) native: Arc<NativeConnection>,
    runtime: Mutex<Runtime>,
    pub(crate) types: Py<ScalarTypes>,
    pub(crate) result_limit: usize,
    tcp_keepalive: Option<u16>,
    configured_send: usize,
    pub(crate) max_send: usize,
    pub(crate) max_receive: usize,
    total_result_limit: usize,
    pub(crate) statement_cache_size: u16,
    tls_snapshot: Option<Arc<sqlaero_core::transport::tls::info::Snapshot>>,
    tls_info_value: OnceLock<Py<crate::tls_info::TlsInfo>>,
    compression_snapshot: Option<sqlaero_core::transport::compression::Options>,
    compression_value: OnceLock<Py<crate::compression::Compression>>,
    pub(crate) local_infile: bool,
    pub(crate) call_slots: OnceLock<String>,
    pub(crate) transaction_scope: Arc<AtomicBool>,
}
impl ConnectionState {
    pub(crate) fn selector(
        py: Python<'_>,
        selector: Option<&Bound<'_, PyAny>>,
        streaming: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(crate::cursor::CursorFormat, bool)> {
        use crate::cursor::CursorFormat::*;
        let (format, selected_stream) = match selector.filter(|value| !value.is_none()) {
            None => (Tuple, false),
            Some(value)
                if let Some(selected) = crate::cursor::async_cursor::selector(py, value) =>
            {
                selected
            }
            Some(value)
                if value.is(py.get_type::<Cursor>()) || value.is(py.get_type::<PyTuple>()) =>
            {
                (Tuple, false)
            }
            Some(value)
                if value.is(py.get_type::<crate::cursor::DictCursor>())
                    || value.is(py.get_type::<pyo3::types::PyDict>()) =>
            {
                (Dict, false)
            }
            Some(value) if value.is(py.get_type::<crate::cursor::SSCursor>()) => (Tuple, true),
            Some(value) if value.is(py.get_type::<crate::cursor::SSDictCursor>()) => (Dict, true),
            Some(value) if value.is(py.get_type::<crate::cursor::ArrowCursor>()) => (Arrow, false),
            Some(value) if value.is(py.get_type::<crate::cursor::SSArrowCursor>()) => (Arrow, true),
            Some(value) if value.is(py.get_type::<crate::cursor::PandasCursor>()) => {
                (Pandas, false)
            }
            Some(value) if value.is(py.get_type::<crate::cursor::SSPandasCursor>()) => {
                (Pandas, true)
            }
            Some(value) if value.is(py.get_type::<crate::cursor::PolarsCursor>()) => {
                (Polars, false)
            }
            Some(value) if value.is(py.get_type::<crate::cursor::SSPolarsCursor>()) => {
                (Polars, true)
            }
            Some(value) => match crate::providers::match_columnar_selector(py, value)? {
                Some(crate::providers::ColumnarProvider::Arrow) => (Arrow, false),
                Some(crate::providers::ColumnarProvider::Pandas) => (Pandas, false),
                Some(crate::providers::ColumnarProvider::Polars) => (Polars, false),
                None => {
                    return Err(errors::builtin_message::<PyTypeError>(
                        py,
                        "cursor must be None, a SQLAero Cursor class, tuple, dict, pyarrow.Table, pandas.DataFrame or polars.DataFrame",
                    ));
                }
            },
        };
        let streaming = streaming
            .filter(|value| !value.is_none())
            .map_or(Ok(selected_stream), |value| {
                config::boolean(value, "streaming")
            })?;
        Ok((format, streaming))
    }

    pub(crate) fn schedule(&self) {
        if !self.native.is_closed() {
            self.scheduled
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn inherited(&self) -> bool {
        self.origin_pid != std::process::id()
    }

    pub(crate) fn compressed(&self) -> bool {
        self.compression_snapshot.is_some()
    }

    pub(crate) fn output_types(&self) -> &Py<crate::types::OutputTypes> {
        self.types.get().output_types()
    }

    /// Keep the guard local to native work. Convert errors only after unlocking.
    pub(crate) fn facts(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, Facts>> {
        self.native.facts.lock().map_err(|error| {
            drop(error.into_inner());
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "confirmed session facts are unavailable",
            )
        })
    }
    fn execution_context(
        &self,
        py: Python<'_>,
    ) -> PyResult<sqlaero_core::session::state::ExecutionContext> {
        use sqlaero_core::session::state::ContextError;
        let context = self.facts(py)?.execution_context(self.max_send);
        context.map_err(|error| {
            let code = match error {
                ContextError::SqlMode => ClientErrorCode::SessionState,
                ContextError::ClientCharset | ContextError::MetadataCharset => {
                    ClientErrorCode::UnsupportedCharset
                }
            };
            errors::client_format(py, code, format_args!("{error}"))
        })
    }
    pub(crate) fn context(&self, py: Python<'_>) -> PyResult<(Context, bool, OutputCodec)> {
        let value = self.execution_context(py)?;
        Ok((value.binding, value.binding.ansi_quotes, value.metadata))
    }
    /// Copy historical auxiliary facts without acquiring command ownership or
    /// consulting live state. This reference cannot authorize SQL execution.
    pub(crate) fn auxiliary_context(
        &self,
        py: Python<'_>,
    ) -> PyResult<sqlaero_core::session::state::ExecutionContext> {
        self.native
            .auxiliary_reference()
            .map_err(|error| errors::access(py, error))?
            .ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "No completely confirmed encoding and SQL-mode reference is available for local SQL projection",
                )
            })
    }
    fn server_timeout(&self, py: Python<'_>, index: usize, name: &str) -> PyResult<u64> {
        let timeout = self.facts(py)?.server_timeouts[index];
        timeout.ok_or_else(|| errors::client_format(py, ClientErrorCode::SessionState, format_args!("MySQL SESSION {name} is no longer reliably confirmed; its previous value is not returned as current")))
    }
    fn escape_impl<'py>(
        &self,
        py: Python<'py>,
        data: &Bound<'py, PyAny>,
        many: Argument<'_>,
        itemize: Argument<'_>,
    ) -> PyResult<Bound<'py, PyAny>> {
        (|| {
            let many = many
                .0
                .as_ref()
                .map_or(Ok(false), |value| config::boolean(value, "many"))?;
            let itemize = itemize
                .0
                .as_ref()
                .map_or(Ok(true), |value| config::boolean(value, "itemize"))?;
            let reference = self.auxiliary_context(py)?;
            crate::target::mysql::binding::escape(
                data,
                many,
                itemize,
                &self.types.borrow(py),
                &reference.binding,
            )
        })()
        .map_err(|error| errors::at(py, error, "connection.escape"))
    }

    fn compression_impl(
        &self,
        py: Python<'_>,
    ) -> PyResult<Option<Py<crate::compression::Compression>>> {
        let Some(snapshot) = self.compression_snapshot else {
            return Ok(None);
        };
        let value = crate::py_util::once_try_init(&self.compression_value, || {
            Py::new(
                py,
                crate::compression::Compression::from_options(py, snapshot)?,
            )
        })?;
        Ok(Some(value.clone_ref(py)))
    }

    fn tls_info_impl(&self, py: Python<'_>) -> PyResult<Option<Py<crate::tls_info::TlsInfo>>> {
        let Some(snapshot) = &self.tls_snapshot else {
            return Ok(None);
        };
        let value = crate::py_util::once_try_init(&self.tls_info_value, || {
            Py::new(py, crate::tls_info::TlsInfo::new(Arc::clone(snapshot)))
        })?;
        Ok(Some(value.clone_ref(py)))
    }

    fn autocommit_impl(&self, py: Python<'_>) -> PyResult<bool> {
        let status = self.facts(py)?.status;
        status
            .map(|status| {
                status.contains(sqlaero_core::protocol::StatusFlags::SERVER_STATUS_AUTOCOMMIT)
            })
            .ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "autocommit has not been reliably confirmed",
                )
            })
    }

    fn multi_statements_impl(&self, py: Python<'_>) -> PyResult<bool> {
        let value = self.facts(py)?.multi_statements;
        value.ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::SessionState,
                "multi_statements has not been reliably confirmed after the previous control request",
            )
        })
    }
}
impl Connection {
    fn schedule_disposal(&self) {
        let _guard = self
            .checkout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.schedule();
    }

    pub(crate) fn check_pid(&self, py: Python<'_>) -> PyResult<()> {
        if self.inherited() {
            self.retire_inherited();
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "Connection belongs to another process",
            ));
        }
        Ok(())
    }
    /// Acquire a safe physical command boundary and release only previously
    /// registered native statement IDs within this same operation's budget.
    pub(crate) fn acquire<'a>(
        &'a self,
        py: Python<'_>,
        budget: &mut IoBudget,
    ) -> Result<CommandLease<'a>, OpError> {
        self.check_pid(py)?;
        let mut lease = self
            .native
            .try_command()
            .map_err(|error| errors::access(py, error))?;
        crate::statement::flush(py, self, &mut lease, budget)?;
        Ok(lease)
    }
    pub(crate) fn ensure_context(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
    ) -> Result<(), OpError> {
        let needed = self.facts(py)?.needs_context();
        if !needed {
            return Ok(());
        }
        OpError::check(py, budget)?;
        // This fixed, unquoted ASCII command is valid independently of SQL
        // mode under MySQL's admitted ASCII-compatible client charsets. Its
        // fields use their returned collation IDs, never a guessed old codec.
        let request = context_request(py, self.max_send)?;
        let job = self.query_job(py, lease, request, false)?;
        let response = self.drive(py, lease, job, budget, CommandRole::InternalControl)?;
        let Response::Rows(rows) = response else {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "execution context confirmation returned no row result",
            )
            .into());
        };
        let confirmed = self.facts(py)?.confirm_context(&rows);
        confirmed.map_err(|error| errors::wire(py, error))?;
        self.native
            .remember_context(self.execution_context(py)?)
            .map_err(|error| errors::access(py, error))?;
        OpError::check(py, budget)
    }
    pub(crate) fn query_job(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        request: Vec<u8>,
        discard: bool,
    ) -> PyResult<Query> {
        let session = lease.info().map_err(|error| errors::access(py, error))?;
        Query::with_pool(
            request,
            session.capabilities,
            session.max_send,
            session.max_receive,
            self.result_limit,
            Arc::clone(&self.native.result_pool),
            discard,
        )
        .map_err(|error| errors::query(py, error))
    }
    fn publish(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        completion: &sqlaero_core::protocol::OkPacket<'_>,
    ) -> PyResult<()> {
        let applied = match self.native.facts.lock() {
            Ok(mut facts) => apply_completion(&mut facts, completion, self.max_send),
            Err(poison) => {
                drop(poison.into_inner());
                lease.invalidate();
                return Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "The connection was retired after confirmed session state was invalidated by a native failure",
                ));
            }
        };
        let reference = applied.map_err(|error| {
            lease.invalidate();
            errors::wire(py, error)
        })?;
        if let Some(reference) = reference {
            self.native.remember_context(reference).map_err(|error| {
                lease.invalidate();
                errors::access(py, error)
            })?;
        }
        Ok(())
    }
    /// Preserve signal provenance until delivery knows whether the session
    /// must be retired. A synchronized local result needs no settlement.
    pub(crate) fn check_delivery(
        &self,
        py: Python<'_>,
        budget: &IoBudget,
        owns_wire: bool,
    ) -> PyResult<()> {
        OpError::check(py, budget).map_err(|error| {
            if owns_wire && matches!(error, OpError::Signal(_)) {
                self.cancel_checkout();
            }
            error.into()
        })
    }

    /// Retire an incomplete exchange using its actual framing/ACK facts. This
    /// common exit also handles original Python control exceptions unchanged.
    fn query_failure(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        error: OpError,
        unavailable: bool,
        keep_unsent: bool,
    ) -> DriveFailure {
        let progress = job.progress();
        let confirmed = job.take_confirmation();
        let outcome = FailureOutcome::classify(&self.native, job, confirmed);
        let signal = matches!(error, OpError::Signal(_));
        if !keep_unsent || progress != RequestProgress::NotSent {
            if signal {
                self.cancel_checkout();
            }
            lease.invalidate();
        }
        let mut failure = DriveFailure::new(py, error.into(), outcome, unavailable, confirmed)
            .with_local(py, job);
        failure.signal = signal;
        failure
    }
    /// Consume a fixed internal exchange completely, keeping its last result.
    /// Public result-chain execution uses drive_set and owns every earlier set.
    pub(crate) fn drive(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        mut job: Query,
        budget: &mut IoBudget,
        role: CommandRole,
    ) -> Result<Response, DriveFailure> {
        loop {
            let response = self.drive_set(py, lease, &mut job, budget, role)?;
            if job.is_finished() {
                return Ok(response);
            }
            if let Err(error) = OpError::check(py, budget) {
                return Err(self.query_failure(py, lease, &mut job, error, false, false));
            }
        }
    }
    pub(crate) fn drive_set(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        budget: &mut IoBudget,
        role: CommandRole,
    ) -> Result<Response, DriveFailure> {
        self.drive_next(py, lease, job, budget, role, Query::advance)
    }
    pub(crate) fn drive_user_set(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        budget: &mut IoBudget,
        data: &[u8],
    ) -> Result<Response, DriveFailure> {
        self.drive_next(
            py,
            lease,
            job,
            budget,
            CommandRole::UserSql,
            |job, channel, budget| job.advance_with_data(channel, budget, data),
        )
    }
    pub(crate) fn drive_stream(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        budget: &mut IoBudget,
        role: CommandRole,
        row_limit: std::num::NonZeroUsize,
    ) -> Result<sqlaero_core::result::text::StreamEvent, DriveFailure> {
        self.drive_next(py, lease, job, budget, role, move |job, channel, budget| {
            job.advance_stream(channel, budget, row_limit)
        })
    }
    pub(crate) fn drive_stream_skip(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        budget: &mut IoBudget,
        remaining: &mut usize,
    ) -> Result<Option<sqlaero_core::result::text::StreamEvent>, DriveFailure> {
        self.drive_next(
            py,
            lease,
            job,
            budget,
            CommandRole::UserSql,
            |job, channel, budget| job.advance_stream_skip(channel, budget, remaining),
        )
    }
    pub(crate) fn drive_managed_set(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        budget: &mut IoBudget,
        role: CommandRole,
    ) -> Result<Managed<Response>, DriveFailure> {
        self.drive_next(py, lease, job, budget, role, Query::advance_managed)
    }
    pub(crate) fn drive_managed_stream(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        budget: &mut IoBudget,
        role: CommandRole,
        row_limit: std::num::NonZeroUsize,
    ) -> Result<Managed<sqlaero_core::result::text::StreamEvent>, DriveFailure> {
        self.drive_next(py, lease, job, budget, role, move |job, channel, budget| {
            job.advance_managed_stream(channel, budget, row_limit)
        })
    }
    fn drive_next<T: Received + Send>(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        job: &mut Query,
        budget: &mut IoBudget,
        role: CommandRole,
        mut advance: impl FnMut(
            &mut Query,
            &mut sqlaero_core::transport::channel::Channel,
            &mut IoBudget,
        ) -> Result<ControlStep<T>, QueryError>
        + Send,
    ) -> Result<T, DriveFailure> {
        // A user command can change result encoding and then return ERR without
        // SESSION_TRACK. Its entry codec cannot certify these diagnostic bytes.
        // Fixed internal controls cannot perform such an unreported change.
        let error_codec = if role == CommandRole::InternalControl {
            match self.facts(py) {
                Ok(facts) => facts.metadata_codec(),
                Err(error) => {
                    return Err(self.query_failure(py, lease, job, error.into(), false, false));
                }
            }
        } else {
            None
        };
        loop {
            // The wire guard stays on this thread. A LOCAL byte slice is
            // immutable and its owner stays on the calling stack.
            let mut io = match lease.query_io() {
                Ok(session) => session,
                Err(error) => {
                    return Err(self.query_failure(
                        py,
                        lease,
                        job,
                        errors::access(py, error).into(),
                        error == sqlaero_core::session::shared::AccessError::Closed,
                        false,
                    ));
                }
            };
            let step = py.detach(|| io.advance(job, budget, &mut advance));
            match step {
                Ok(ControlStep::Ready(response)) => {
                    if let Some(completion) = response.completion()
                        && let Err(error) = self.publish(py, lease, completion)
                    {
                        // Only Query's actual whole-command facts certify a
                        // final response. A public set or managed OUT may still
                        // have MORE/unread data, or queued business delivery.
                        return Err(self
                            .query_failure(py, lease, job, error.into(), false, false)
                            .with_command_set_confirmation(response.command_set_confirmation()));
                    }
                    return Ok(response);
                }
                Ok(ControlStep::Control) => {
                    if let Err(error) = py.check_signals() {
                        return Err(self.query_failure(
                            py,
                            lease,
                            job,
                            OpError::Signal(error),
                            false,
                            true,
                        ));
                    }
                    if let Err(error) = budget.check() {
                        return Err(self.query_failure(
                            py,
                            lease,
                            job,
                            errors::timeout(py, error).into(),
                            true,
                            true,
                        ));
                    }
                }
                Err(error) => {
                    if let QueryError::Paused(memory) = &error
                        && job.resource_paused()
                    {
                        // This exact core state owns the complete unconsumed
                        // row packet. No transport/parser failure is forgiven,
                        // and no session facts or wire lease are invalidated.
                        let kind = if job.pause_was_deferred() {
                            ResourcePause::Deferred
                        } else {
                            ResourcePause::from_memory(memory)
                        };
                        let mapped = errors::query_with_codec(py, &error, error_codec);
                        let failure = DriveFailure::new(
                            py,
                            mapped,
                            FailureOutcome::Paused(kind),
                            false,
                            None,
                        )
                        .with_local(py, job);
                        return Err(failure);
                    }
                    // A post-End managed shape error still owns a real set
                    // completion. Publish it before retiring the unfinished
                    // exchange; it does not confirm the complete CALL.
                    let managed_publication_error =
                        job.take_managed_completion()
                            .and_then(|(completion, _metadata_status)| {
                                self.publish(py, lease, &completion).err()
                            });
                    if let QueryError::Result(ResultError::Server(_)) = &error {
                        record_server_error(&self.native, role);
                        let mapped = errors::query_with_codec(py, &error, error_codec);
                        if let Some(secondary) = managed_publication_error {
                            errors::additional(
                                py,
                                &mapped,
                                secondary,
                                "publishing managed output state",
                            );
                        }
                        let failure =
                            DriveFailure::new(py, mapped, FailureOutcome::ServerErr, false, None)
                                .with_local(py, job);
                        return Err(failure);
                    }
                    let unavailable = unavailable(&error);
                    let keep_unsent = job.discarded_unsent_command()
                        || matches!(
                            error,
                            QueryError::Channel(
                                sqlaero_core::transport::channel::ChannelError::Timeout(_)
                                    | sqlaero_core::transport::channel::ChannelError::Transport(
                                        sqlaero_core::transport::socket::TransportError::Timeout(_)
                                    )
                            )
                        );
                    let mapped = errors::query_with_codec(py, &error, error_codec);
                    if let Some(secondary) = managed_publication_error {
                        errors::additional(
                            py,
                            &mapped,
                            secondary,
                            "publishing managed output state",
                        );
                    }
                    return Err(self.query_failure(
                        py,
                        lease,
                        job,
                        mapped.into(),
                        unavailable,
                        keep_unsent,
                    ));
                }
            }
        }
    }
    pub(crate) fn control(&self, py: Python<'_>, sql: &[u8]) -> PyResult<()> {
        let mut budget = self.runtime(py)?.timeouts.operation();
        let mut lease = self.acquire(py, &mut budget)?;
        self.control_with(py, &mut lease, sql, &mut budget)
    }
    pub(crate) fn control_with(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        sql: &[u8],
        budget: &mut IoBudget,
    ) -> PyResult<()> {
        self.control_operation(py, lease, sql, budget, &mut ControlAttempt::default())
            .map_err(PyErr::from)
    }
    pub(crate) fn control_operation(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        sql: &[u8],
        budget: &mut IoBudget,
        attempt: &mut ControlAttempt,
    ) -> Result<(), OpError> {
        OpError::check(py, budget)?;
        let mut request = Vec::new();
        writer::append(&mut request, &[3], self.max_send)
            .map_err(|error| errors::wire(py, error))?;
        writer::append(&mut request, sql, self.max_send)
            .map_err(|error| errors::wire(py, error))?;
        let job = self.query_job(py, lease, request, true)?;
        OpError::check(py, budget)?;
        if let Err(failure) = self.drive(py, lease, job, budget, CommandRole::InternalControl) {
            attempt.outcome = failure.outcome;
            failure.outcome.note_transaction(py, &failure.error, sql);
            return Err(failure.into());
        }
        attempt.outcome = FailureOutcome::Confirmed;
        OpError::check(py, budget)?;
        Ok(())
    }
    fn set_server_timeout(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        index: usize,
        name: &str,
        stage: &'static str,
    ) -> PyResult<()> {
        (|| {
            let mut budget = self.runtime(py)?.timeouts.operation();
            let (number, limit, mut lease) = parse_server_timeout(value, name, || {
                let lease = self.acquire(py, &mut budget)?;
                let limit = lease
                    .info()
                    .map_err(|error| errors::access(py, error))?
                    .max_send;
                Ok((limit, lease))
            })?;
            if let errors::SignedInteger::Small(requested) = &number {
                let current = self.facts(py)?.server_timeouts[index];
                if current.map(i128::from) == Some(*requested) {
                    return Ok(());
                }
            }
            let sql = server_timeout_sql(py, number, name, limit, &budget)?;
            self.control_with(py, &mut lease, &sql, &mut budget)
        })()
        .map_err(|error| errors::at(py, error, stage))
    }
    fn savepoint(
        &self,
        py: Python<'_>,
        name: &Bound<'_, PyAny>,
        action: command::SavepointAction,
    ) -> PyResult<()> {
        let mut budget = self.runtime(py)?.timeouts.operation();
        let mut lease = self.acquire(py, &mut budget)?;
        self.ensure_context(py, &mut lease, &mut budget)?;
        let context = self.context(py)?.0;
        let request = command::savepoint(name, action, &context, &budget)?;
        let job = self.query_job(py, &mut lease, request, true)?;
        self.drive(
            py,
            &mut lease,
            job,
            &mut budget,
            CommandRole::InternalControl,
        )?;
        crate::control::check(py, &budget)
    }
    pub(crate) fn confirm_session_state(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
    ) -> Result<bool, OpError> {
        // Arbitrary SQL may invalidate the tracker or schema. Reuse the same
        // complete confirmation before further initialization or prepared
        // context reuse; a known ordinary-command context avoids this query.
        let mut request = Vec::new();
        writer::append(
            &mut request,
            sqlaero_core::session::initialize::CONFIRM_FACTS_SQL,
            self.max_send,
        )
        .map_err(|error| errors::wire(py, error))?;
        let job = self.query_job(py, lease, request, false)?;
        let response = self.drive(py, lease, job, budget, CommandRole::UserSql)?;
        let Response::Rows(rows) = response else {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "session state confirmation returned no row result",
            )
            .into());
        };
        let result = {
            let mut facts = self.facts(py)?;
            facts.confirm_initialization(&rows)
        };
        let tracking_ready = result.map_err(|error| errors::wire(py, error))?;
        self.native
            .remember_context(self.execution_context(py)?)
            .map_err(|error| errors::access(py, error))?;
        OpError::check(py, budget)?;
        Ok(tracking_ready)
    }
    fn initialize_sql(
        &self,
        py: Python<'_>,
        units: &[String],
        budget: &mut IoBudget,
    ) -> Result<(), OpError> {
        let mut lease = self.acquire(py, budget)?;
        let mut tracking_ready = true;
        for (index, sql) in units.iter().enumerate() {
            let mut executed = false;
            let result = (|| {
                self.ensure_context(py, &mut lease, budget)?;
                let context = self.context(py)?.0;
                let mut request = Vec::new();
                writer::append(&mut request, b"\x03", context.limit)
                    .map_err(|error| errors::wire(py, error))?;
                let checkpoint = InitCheckpoint {
                    budget,
                    interrupted: std::cell::Cell::new(false),
                };
                text::sql_utf8(py, sql, &mut request, &context, &checkpoint).map_err(|error| {
                    if checkpoint.interrupted.get() {
                        OpError::Signal(error)
                    } else {
                        OpError::Failure(error)
                    }
                })?;
                let job = self.query_job(py, &mut lease, request, true)?;
                self.drive(py, &mut lease, job, budget, CommandRole::UserSql)?;
                executed = true;
                tracking_ready = self.confirm_session_state(py, &mut lease, budget)?;
                OpError::check(py, budget)
            })();
            if let Err(primary) = result {
                note_init(py, primary.error(), index, executed);
                return Err(primary);
            }
        }
        if !tracking_ready {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "init_sql left required session tracking disabled or incomplete (session_track_system_variables / session_track_schema / session_track_state_change); the Connection was not returned and the configuration was not changed back",
            ).into());
        }
        self.ensure_context(py, &mut lease, budget)?;
        if !self.context(py)?.0.utc_confirmed {
            return Err(errors::client(
                py,
                ClientErrorCode::SessionState,
                "init_sql did not leave a reliably confirmed UTC time_zone '+00:00'; the Connection was not returned and the setting was not changed back",
            ).into());
        }
        self.facts(py)?
            .confirm_delivery()
            .map_err(|error| errors::wire(py, error))?;
        OpError::check(py, budget)
    }
}
impl Connection {
    fn show_warnings_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        (|| {
            let snapshot = self.runtime(py)?;
            let mut budget = snapshot.timeouts.operation();
            let options = snapshot.options;
            drop(snapshot);
            let mut lease = self.acquire(py, &mut budget)?;
            crate::control::check(py, &budget)?;
            let mut request = Vec::new();
            writer::append(&mut request, b"\x03SHOW WARNINGS", self.max_send)
                .map_err(|error| errors::wire(py, error))?;
            let job = self.query_job(py, &mut lease, request, false)?;
            let response = self.drive(
                py,
                &mut lease,
                job,
                &mut budget,
                CommandRole::InternalControl,
            )?;
            let Response::Rows(rows) = response else {
                return Err(errors::wire(
                    py,
                    sqlaero_core::protocol::framing::WireError::Malformed(
                        "SHOW WARNINGS returned no row result",
                    ),
                ));
            };
            crate::diagnostics::warnings(py, rows, self.output_types().get(), options, &budget)
        })()
        .map_err(|error| errors::at(py, error, "connection.show_warnings"))
    }

    fn create_savepoint_impl(&self, py: Python<'_>, name: &Bound<'_, PyAny>) -> PyResult<()> {
        self.savepoint(py, name, command::SavepointAction::Create)
            .map_err(|error| errors::at(py, error, "connection.create_savepoint"))
    }

    fn rollback_to_savepoint_impl(&self, py: Python<'_>, name: &Bound<'_, PyAny>) -> PyResult<()> {
        self.savepoint(py, name, command::SavepointAction::Rollback)
            .map_err(|error| errors::at(py, error, "connection.rollback_to_savepoint"))
    }

    fn release_savepoint_impl(&self, py: Python<'_>, name: &Bound<'_, PyAny>) -> PyResult<()> {
        self.savepoint(py, name, command::SavepointAction::Release)
            .map_err(|error| errors::at(py, error, "connection.release_savepoint"))
    }

    fn cursor_impl(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        cursor: Option<&Bound<'_, PyAny>>,
        streaming: Option<&Bound<'_, PyAny>>,
        prepared: Argument<'_>,
    ) -> PyResult<Py<PyAny>> {
        slf.open(py)?;
        let (format, streaming) = ConnectionState::selector(py, cursor, streaming)?;
        let prepared = prepared
            .0
            .as_ref()
            .map_or(Ok(false), |value| config::boolean(value, "prepared"))?;
        let options = slf.runtime(py)?.options;
        let types = slf.output_types().clone_ref(py);
        crate::cursor::CursorCore::create(
            py,
            slf.into(),
            types,
            options,
            format,
            streaming,
            prepared,
        )
        .map(|value| value.object(py))
    }

    fn transaction_impl(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        cursor: Option<&Bound<'_, PyAny>>,
        streaming: Option<&Bound<'_, PyAny>>,
        prepared: Argument<'_>,
    ) -> PyResult<crate::transaction::Transaction> {
        slf.open(py)?;
        let (format, streaming) = ConnectionState::selector(py, cursor, streaming)?;
        let prepared = prepared
            .0
            .as_ref()
            .map_or(Ok(false), |value| config::boolean(value, "prepared"))?;
        let scope = Arc::clone(&slf.transaction_scope);
        Ok(crate::transaction::Transaction::new(
            slf.into(),
            scope,
            format,
            streaming,
            prepared,
        ))
    }

    pub(crate) fn close_impl(&self, py: Python<'_>) -> PyResult<()> {
        self.check_pid(py)?;
        let mut ticket = self.checkout.lock().unwrap_or_else(|e| e.into_inner());
        let mut lease = match self.native.try_close_command() {
            Ok(lease) => lease,
            Err(sqlaero_core::session::shared::AccessError::Closed) => {
                let lost = ticket.take();
                drop(ticket);
                if let Some(checkout) = lost {
                    checkout.discard();
                }
                return Ok(());
            }
            Err(error) => {
                drop(ticket);
                return Err(errors::at(
                    py,
                    errors::access(py, error),
                    "connection.close",
                ));
            }
        };
        if let Some(checkout) = ticket.take() {
            let scheduled = self.scheduled.load(std::sync::atomic::Ordering::Acquire);
            let physical = lease.take_physical().ok();
            drop(ticket);
            return checkout.give_back(py, physical, scheduled);
        }
        drop(ticket);
        if lease.has_owned_response() {
            lease.invalidate();
            return Ok(());
        }
        let snapshot = self.runtime(py)?.timeouts;
        Self::quit(py, lease, snapshot)
            .map_err(|error| errors::at(py, error.into(), "connection.close"))
    }

    pub(crate) fn quit(
        py: Python<'_>,
        lease: CommandLease<'_>,
        snapshot: ClientTimeouts,
    ) -> Result<(), OpError> {
        let mut budget = IoBudget::new(
            TimeoutKind::Operation,
            snapshot.operation,
            None,
            snapshot.write,
        );

        let mut job = NativeClose::new(lease).map_err(|error| close_error(py, error))?;
        loop {
            let step = {
                let mut io = job.io().map_err(|error| close_error(py, error))?;
                py.detach(|| io.advance(&mut budget))
                    .map_err(|error| close_error(py, error))?
            };
            match step {
                ControlStep::Ready(()) => return Ok(()),
                ControlStep::Control => OpError::check(py, &budget)?,
            }
        }
    }

    fn set_multi_statements_impl(
        &self,
        py: Python<'_>,
        enabled: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        (|| {
            let mut budget = self.runtime(py)?.timeouts.operation();
            let enabled = config::boolean(enabled, "enabled")?;
            let mut lease = self.acquire(py, &mut budget)?;
            crate::control::check(py, &budget)?;
            if self.facts(py)?.multi_statements == Some(enabled) {
                return Ok(());
            }
            self.send_multi_option(py, &mut lease, &mut budget, enabled)
                .map_err(PyErr::from)
        })()
        .map_err(|error| errors::at(py, error, "connection.set_multi_statements"))
    }

    fn send_multi_option(
        &self,
        py: Python<'_>,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        enabled: bool,
    ) -> Result<(), OpError> {
        let mut bytes = Vec::new();
        writer::append(&mut bytes, &[0x1b, u8::from(!enabled), 0], self.max_send)
            .map_err(|error| errors::wire(py, error))?;
        let job = self.query_job(py, lease, bytes, false)?;
        let result = self.drive(py, lease, job, budget, CommandRole::InternalControl);
        let confirmed = result
            .as_ref()
            .map_or_else(|failure| failure.confirmation().is_some(), |_| true);
        let unknown = result
            .as_ref()
            .err()
            .is_some_and(|failure| failure.outcome.unknown());
        if confirmed || unknown {
            self.facts(py)?.multi_statements = confirmed.then_some(enabled);
        }
        result?;
        OpError::check(py, budget)
    }
    fn set_autocommit_impl(&self, py: Python<'_>, enabled: &Bound<'_, PyAny>) -> PyResult<()> {
        (|| {
            let mut budget = self.runtime(py)?.timeouts.operation();
            let enabled = config::boolean(enabled, "enabled")?;
            let mut lease = self.acquire(py, &mut budget)?;
            let status = self.facts(py)?.status;
            if status.is_some_and(|status| {
                status.contains(sqlaero_core::protocol::StatusFlags::SERVER_STATUS_AUTOCOMMIT)
                    == enabled
            }) {
                return Ok(());
            }
            self.control_with(
                py,
                &mut lease,
                if enabled {
                    b"SET SESSION autocommit=1"
                } else {
                    b"SET SESSION autocommit=0"
                },
                &mut budget,
            )
        })()
        .map_err(|error| errors::at(py, error, "connection.set_autocommit"))
    }

    fn begin_impl(&self, py: Python<'_>) -> PyResult<()> {
        self.control(py, b"START TRANSACTION")
            .map_err(|error| errors::at(py, error, "connection.begin"))
    }

    fn commit_impl(&self, py: Python<'_>) -> PyResult<()> {
        self.control(py, b"COMMIT AND NO CHAIN NO RELEASE")
            .map_err(|error| errors::at(py, error, "connection.commit"))
    }

    fn rollback_impl(&self, py: Python<'_>) -> PyResult<()> {
        self.control(py, b"ROLLBACK AND NO CHAIN NO RELEASE")
            .map_err(|error| errors::at(py, error, "connection.rollback"))
    }

    fn ping_impl(&self, py: Python<'_>) -> PyResult<bool> {
        self.check_pid(py)?;
        let result = (|| {
            let mut budget = self.runtime(py)?.timeouts.operation();
            let mut lease = match self.native.try_command() {
                Ok(value) => value,
                Err(sqlaero_core::session::shared::AccessError::Closed) => return Ok(false),
                Err(error) => return Err(errors::access(py, error)),
            };
            match crate::statement::flush(py, self, &mut lease, &mut budget) {
                Ok(()) => (),
                Err(failure) if failure.is_unavailable(py) => return Ok(false),
                Err(failure) => return Err(failure.into()),
            }
            let mut request = Vec::new();
            request
                .try_reserve_exact(1)
                .map_err(|_| errors::memory_error(py))?;
            request.push(14);
            let job = self.query_job(py, &mut lease, request, true)?;
            match self.drive(
                py,
                &mut lease,
                job,
                &mut budget,
                CommandRole::InternalControl,
            ) {
                Ok(_) => {
                    py.check_signals()?;
                    Ok(!self.native.is_closed() && budget.check().is_ok())
                }
                Err(failure) if failure.is_unavailable(py) => Ok(false),
                Err(failure) => Err(failure.error),
            }
        })();
        result.map_err(|error| errors::at(py, error, "connection.ping"))
    }

    fn enter_context<'py>(slf: PyRef<'py, Self>, py: Python<'py>) -> PyResult<PyRef<'py, Self>> {
        slf.open(py)?;
        Ok(slf)
    }

    fn exit_context(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        match self.close_impl(py) {
            Ok(()) => Ok(false),
            Err(error) if !value.is_none() => {
                errors::additional(
                    py,
                    &PyErr::from_value(value.clone()),
                    error,
                    "connection.close",
                );
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

macro_rules! connection_api {
    ($class:ident, {$($methods:tt)*}, $(($name:ident,$set:ident,$doc:literal)),* $(,)?) => {
        impl $class {
            pub(crate) fn runtime(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, Runtime>> {
                self.check_pid(py)?;
                self.runtime.lock().map_err(|error| {
                    drop(error.into_inner());
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "Connection configuration was invalidated by a native failure",
                    )
                })
            }
            pub(crate) fn open(&self, py: Python<'_>) -> PyResult<()> {
                self.check_pid(py)?;
                if self.native.is_closed() {
                    Err(errors::client(
                        py,
                        ClientErrorCode::SessionState,
                        "Connection is closed or permanently retired",
                    ))
                } else {
                    Ok(())
                }
            }
            fn modify(&self, py: Python<'_>, name: &str) -> PyResult<MutexGuard<'_, Runtime>> {
                let runtime = self.runtime(py)?;
                if self.native.is_closed() {
                    drop(runtime);
                    return Err(errors::client_format(
                        py,
                        ClientErrorCode::SessionState,
                        format_args!(
                            "Cannot modify Connection.{name} because this connection is closed or retired. Its saved value remains readable."
                        ),
                    ));
                }
                Ok(runtime)
            }
            fn connect_timeout_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                let value = self.runtime(py)?.timeouts.connect;
                config::timeout_object(py, value)
            }

            fn read_timeout_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                let value = self.runtime(py)?.timeouts.read;
                config::timeout_object(py, value)
            }

            fn set_read_timeout_impl(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                let value = config::timeout(Some(value), "read_timeout")?;
                self.modify(py, "read_timeout")?.timeouts.read = value;
                Ok(())
            }

            fn write_timeout_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                let value = self.runtime(py)?.timeouts.write;
                config::timeout_object(py, value)
            }

            fn set_write_timeout_impl(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                let value = config::timeout(Some(value), "write_timeout")?;
                self.modify(py, "write_timeout")?.timeouts.write = value;
                Ok(())
            }

            fn operation_timeout_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                let value = self.runtime(py)?.timeouts.operation;
                config::timeout_object(py, value)
            }

            fn set_operation_timeout_impl(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                let value = config::timeout(Some(value), "operation_timeout")?;
                self.modify(py, "operation_timeout")?.timeouts.operation = value;
                Ok(())
            }


        }
        #[pymethods]
        impl $class {
            fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
                crate::py_util::no_pickle(py, concat!(stringify!($class), " objects cannot be pickled"))
            }

            fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
                self.__reduce__(py)
            }

            /// Encode supported values locally as SQL str fragments, parameter
            /// tuples or row lists. many and itemize are exact bool. This uses
            /// the last confirmed encoding reference, including while busy or
            /// closed, and never executes SQL or changes any Cursor result.
            /// No SQL deadline or result-memory quota applies. Strings that
            /// cannot round-trip losslessly through that encoding raise ValueError.
            #[pyo3(signature=(data,*,many=Argument::default(),itemize=Argument::default()))]
            #[pyo3(text_signature="($self, data, *, many=False, itemize=True)")]
            pub(crate) fn escape<'py>(&self, py: Python<'py>, data: &Bound<'py, PyAny>, many: Argument<'_>, itemize: Argument<'_>) -> PyResult<Bound<'py, PyAny>> { self.escape_impl(py, data, many, itemize) }
            $(#[getter] #[doc=$doc]
            fn $name(&self, py: Python<'_>) -> PyResult<bool> { Ok(self.runtime(py)?.options.$name) }
            #[setter] fn $set(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
                let value=config::boolean(value,stringify!($name))?;
                self.modify(py,stringify!($name))?.options.$name=value; Ok(())
            })*
            /// Whether disposal was requested before close.
            #[getter]
            fn close_scheduled(&self) -> bool {
                self.scheduled.load(std::sync::atomic::Ordering::Acquire)
            }
            /// Mark this connection for disposal when returned. Closed connections are unchanged.
            fn schedule_close(&self) {
                self.schedule_disposal();
            }
            /// True after irreversible local retirement begins. This does not
            /// confirm server transaction completion or finished cleanup.
            #[getter] fn closed(&self) -> bool { self.native.is_closed() }
            /// Actual handshake server version; remains readable after close.
            #[getter] fn server_version(&self) -> &str { &self.native.metadata.version }
            /// Actual server connection ID; remains readable after close.
            #[getter] fn connection_id(&self) -> u32 { self.native.metadata.connection_id }
            /// Actual negotiated LOCAL upload capability; strict opt-in at
            /// connect, default False. Each upload also requires its own
            /// load_local source. Reading performs no I/O and remains
            /// valid after close; this grants no server-selected file access.
            #[getter] fn local_infile(&self) -> bool { self.local_infile}
            /// Actual negotiated compression as an immutable cached snapshot,
            /// or None when uncompressed. This is independent of the original
            /// permission configuration, sends no SQL and remains readable
            /// after close. The zstd level is None for a zlib snapshot.
            #[getter] fn compression(&self, py: Python<'_>) -> PyResult<Option<Py<crate::compression::Compression>>> { self.compression_impl(py) }
            /// Actual immutable TLS diagnostics, or None for a plain channel.
            /// Facts and peer certificates remain available after close. Details
            /// are decoded lazily and successful Python representations reused.
            /// Access sends no SQL and never needs the network command lease.
            #[getter] fn tls_info(&self, py: Python<'_>) -> PyResult<Option<Py<crate::tls_info::TlsInfo>>> { self.tls_info_impl(py) }
            /// Client-side establishment timeout in seconds. None disables
            /// its total limit. Read-only after creation and readable after close.
            /// Default 10; exact positive int/float or None, excluding bool and numeric
            /// subclasses. Minimum 1ns, nearest nanosecond with ties-to-even.
            /// Whole saved seconds read as int and subsecond values as float. Invalid type/value
            /// raises TypeError/ValueError. Covers configuration, authentication
            /// and required initialization, without an extra network cleanup grace.
            #[getter] fn connect_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> { self.connect_timeout_impl(py) }
            /// TCP idle seconds before probing, or None for Unix or disabled probes.
            /// Read-only and available after close.
            #[getter]
            fn tcp_keepalive<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, pyo3::types::PyInt>>> {
                self.tcp_keepalive.map(|n| crate::py_util::int_u64(py,n.into())).transpose()
            }
            /// Client-side read wait without progress, in seconds. None
            /// disables it. Local assignment affects only subsequent operations,
            /// sends no SQL, and is rejected after this connection is retired.
            /// Default None; exact positive int/float or None, excluding bool and numeric
            /// subclasses. Minimum 1ns, nearest nanosecond with ties-to-even.
            /// Whole saved seconds read as int and subsecond values as float. Invalid type/value
            /// raises TypeError/ValueError. Progress restarts only this interval;
            /// readiness does not. Does not cap a complete response. Saved values
            /// remain readable after close; expiry does not prove SQL cancellation.
            #[getter] fn read_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> { self.read_timeout_impl(py) }
            #[setter] fn set_read_timeout(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> { self.set_read_timeout_impl(py, value) }
            /// Client-side write wait without progress, in seconds. None
            /// disables it; actual progress restarts only this wait interval.
            /// Local assignment affects subsequent operations, sends no SQL,
            /// and fails after close while the saved value remains readable.
            /// Default None; exact positive int/float or None, excluding bool and numeric
            /// subclasses. Minimum 1ns, nearest nanosecond with ties-to-even.
            /// Whole saved seconds read as int and subsecond values as float. Invalid type/value
            /// raises TypeError/ValueError. Does not cap a complete upload; the
            /// connect/operation deadline may expire earlier. Expiry does not
            /// prove server cancellation or confirmed transaction rollback.
            #[getter] fn write_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> { self.write_timeout_impl(py) }
            #[setter] fn set_write_timeout(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> { self.set_write_timeout_impl(py, value) }
            /// Client-side total timeout for one operation in seconds,
            /// beginning before binding and shared by all batches and internal
            /// confirmations. Progress does not restart it. None disables it.
            /// Local assignment affects subsequent operations and sends no SQL;
            /// after close modification fails but the saved value stays readable.
            /// Default None; exact positive int/float or None, excluding bool and numeric
            /// subclasses. Minimum 1ns, nearest nanosecond with ties-to-even.
            /// Whole saved seconds read as int and subsecond values as float. Invalid type/value
            /// raises TypeError/ValueError. Includes request preparation, reception
            /// and state/result publication, but not buffered fetching or user
            /// transaction-block code. Expiry grants no new network cleanup period
            /// and does not prove SQL cancellation or confirmed rollback.
            #[getter] fn operation_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> { self.operation_timeout_impl(py) }
            #[setter] fn set_operation_timeout(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> { self.set_operation_timeout_impl(py, value) }
            /// Configured client send limit in bytes; server/protocol limits may
            /// be lower. Read-only and reliably readable after close.
            #[getter] fn max_allowed_packet(&self) -> usize { self.configured_send }
            /// Configured client logical receive limit in bytes, readable after close.
            #[getter] fn max_received_packet(&self) -> usize { self.max_receive }
            /// Native per-result capacity limit in bytes, readable after close.
            /// The limit covers the construction peak, retained RowBatch buffers
            /// and buffers held by live failed-export tracebacks. Independent
            /// outputs leave connection accounting on successful handover.
            #[getter] fn result_memory_limit(&self) -> usize { self.result_limit }
            /// Aggregate native result capacity limit in bytes, readable after close.
            /// The limit covers the construction peak, retained RowBatch buffers
            /// and buffers held by live failed-export tracebacks. Independent
            /// outputs leave connection accounting on successful handover.
            #[getter] fn total_result_memory_limit(&self) -> usize { self.total_result_limit }
            /// Maximum SQL entries per physical connection. Zero disables caching. Readable after close.
            #[getter] fn statement_cache_size(&self) -> u16 { self.statement_cache_size }
            /// Confirmed MySQL autocommit mode; no network read is performed.
            /// Unknown facts raise InterfaceError, including after close.
            #[getter] fn autocommit(&self, py: Python<'_>) -> PyResult<bool> { self.autocommit_impl(py) }
            /// Confirmed permission for multiple statements in one text
            /// request. This is read-only and remains readable after close
            /// when known. It does not disable a CALL's multiple results or
            /// the separate prepared-statement protocol. Unknown raises
            /// InterfaceError; reading never sends a command.
            #[getter] fn multi_statements(&self, py: Python<'_>) -> PyResult<bool> { self.multi_statements_impl(py) }
            /// MySQL server-side session seconds for waiting for more uploaded
            /// client data. The initial actual value is read even when omitted
            /// from connect. Cached reads send no SQL and remain valid after
            /// close; unknown facts raise InterfaceError rather than return stale data.
            /// connect(None) preserves then confirms the actual server default;
            /// it does not disable the server timeout. Reading sends no SQL.
            #[getter] fn net_read_timeout(&self, py: Python<'_>) -> PyResult<u64> { self.server_timeout(py, 0, "net_read_timeout") }
            /// MySQL server-side session seconds for writing to this client;
            /// distinct from client-side write_timeout. Reliable cached reads
            /// remain available after close and never send SQL. Unknown raises InterfaceError.
            /// connect(None) preserves then confirms the actual server default;
            /// it does not disable the server timeout. Reading sends no SQL.
            #[getter] fn net_write_timeout(&self, py: Python<'_>) -> PyResult<u64> { self.server_timeout(py, 1, "net_write_timeout") }
            /// MySQL server-side session idle timeout in whole seconds. This
            /// cached fact is not a client operation timer or a live health check.
            /// Reliable values remain readable after close; unknown raises InterfaceError.
            /// connect(None) preserves then confirms the actual server default;
            /// it does not disable the server timeout. Reading sends no SQL.
            #[getter] fn wait_timeout(&self, py: Python<'_>) -> PyResult<u64> { self.server_timeout(py, 2, "wait_timeout") }
            /// MySQL server-side InnoDB row-lock wait timeout in whole seconds;
            /// it does not control metadata locks or guarantee transaction rollback.
            /// Reliable cached values remain readable after close; unknown raises InterfaceError.
            /// connect(None) preserves then confirms the actual server default;
            /// it does not disable the server timeout. Reading sends no SQL.
            #[getter] fn innodb_lock_wait_timeout(&self, py: Python<'_>) -> PyResult<u64> { self.server_timeout(py, 3, "innodb_lock_wait_timeout") }

            $($methods)*
        }
    }
}
use crate::async_connection::AsyncConnection;
macro_rules! connection_classes {
    ($($options:tt)*) => {
        connection_api!(Connection, {
            /// Read the current MySQL warning area explicitly as ordered
            /// (Level: str, Code: int, Message: str) tuples. This sends exactly
            /// SHOW WARNINGS, preserves existing Cursor results and never tries
            /// to reconstruct historical warnings. A busy connection is refused.
            /// Only messages still retained by MySQL can be returned.
            fn show_warnings<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> { self.show_warnings_impl(py) }
            /// Create or replace one backtick-quoted MySQL savepoint. No local
            /// savepoint registry or automatic transaction boundary is added.
            /// Success alone does not guarantee a retained savepoint: MySQL
            /// may end transactions through autocommit or implicit DDL commits.
            fn create_savepoint(&self, py: Python<'_>, name: &Bound<'_, PyAny>) -> PyResult<()> { self.create_savepoint_impl(py, name) }
            /// Roll back the current transaction to one quoted savepoint.
            /// MySQL decides whether the name exists; its error is preserved.
            fn rollback_to_savepoint(&self, py: Python<'_>, name: &Bound<'_, PyAny>) -> PyResult<()> { self.rollback_to_savepoint_impl(py, name) }
            /// Release one quoted savepoint without committing the transaction.
            fn release_savepoint(&self, py: Python<'_>, name: &Bound<'_, PyAny>) -> PyResult<()> { self.release_savepoint_impl(py, name) }
            /// Create a cursor without sending SQL. Decode defaults are copied now. Later
            /// changes to the connection leave this cursor unchanged.
            ///
            /// Choose None (tuple rows), tuple, dict, a built-in SQLAero cursor class or the
            /// exact already imported pyarrow.Table, pandas.DataFrame or polars.DataFrame
            /// class. Selection imports no packages. streaming=None preserves the class mode
            /// (buffered by default). An exact bool selects streaming (True) or buffered
            /// (False) within the format. prepared requires an exact bool and fixes the
            /// cursor protocol to prepared (True) or text (False). Execution loads required
            /// packages on demand and checks minimum versions before sending SQL.
            #[pyo3(signature=(cursor=None,*,streaming=None,prepared=Argument::default()))]
            #[pyo3(text_signature="($self, cursor=None, *, streaming=None, prepared=False)")]
            fn cursor(slf: PyRef<'_, Self>, py: Python<'_>, cursor: Option<&Bound<'_, PyAny>>, streaming: Option<&Bound<'_, PyAny>>, prepared: Argument<'_>) -> PyResult<Py<PyAny>> { Self::cursor_impl(slf, py, cursor, streaming, prepared) }
            /// Return a managed transaction. Entry copies current decode defaults and checks
            /// required packages and minimum versions on demand before BEGIN.
            ///
            /// Choose None (tuple rows), tuple, dict, a built-in SQLAero cursor class or the
            /// exact already imported pyarrow.Table, pandas.DataFrame or polars.DataFrame
            /// class. Selection imports no packages. streaming=None preserves the class mode
            /// (buffered by default). An exact bool selects streaming (True) or buffered
            /// (False) within the format. prepared requires an exact bool and fixes the
            /// cursor protocol to prepared (True) or text (False). Existing transactions and
            /// managed scopes are rejected. Manual boundaries remain allowed. Exit drains the
            /// cursor, commits on success or rolls back on failure, then closes the cursor
            /// under the shared cleanup deadline. Only the current transaction is ended.
            #[pyo3(signature=(cursor=None,*,streaming=None,prepared=Argument::default()))]
            #[pyo3(text_signature="($self, cursor=None, *, streaming=None, prepared=False)")]
            fn transaction(slf: PyRef<'_, Self>, py: Python<'_>, cursor: Option<&Bound<'_, PyAny>>, streaming: Option<&Bound<'_, PyAny>>, prepared: Argument<'_>) -> PyResult<crate::transaction::Transaction> { Self::transaction_impl(slf, py, cursor, streaming, prepared) }
            /// Return a pooled connection or retire a standalone connection.
            /// Pool cleanup uses connect_timeout. For standalone connections, an idle unread stream is
            /// retired locally without draining or sending a new command. On
            /// a synchronized idle channel, COM_QUIT is sent without a response.
            /// Only write_timeout and operation_timeout apply; read_timeout is not used.
            /// If both applicable limits are None, there is no library-imposed deadline.
            /// Sending failure still performs local transport cleanup and keeps the connection retired.
            /// Timeout or interruption grants no fresh network budget or cleanup grace.
            /// Repeated completed close returns None; overlapping operations raise InterfaceBusyError.
            fn close(&self, py: Python<'_>) -> PyResult<()> { self.close_impl(py) }
            /// Change the protocol permission using COM_SET_OPTION, accepting
            /// exact bool only. The saved value changes only on a complete
            /// acknowledgement. A confirmed equal value sends no command, but
            /// still rejects closed connections and overlapping/unread work.
            /// Requests are never replayed after an unknown response.
            fn set_multi_statements(&self, py: Python<'_>, enabled: &Bound<'_, PyAny>) -> PyResult<()> { self.set_multi_statements_impl(py, enabled) }
            /// Change server SESSION autocommit after acquiring command ownership.
            /// A reliably confirmed same value sends no request and is not a ping.
            fn set_autocommit(&self, py: Python<'_>, enabled: &Bound<'_, PyAny>) -> PyResult<()> { self.set_autocommit_impl(py, enabled) }
            /// Set MySQL SESSION net_read_timeout to a positive whole-second
            /// int. None/bool/float are rejected. Reliable same-value updates
            /// acquire command ownership but send no SQL; changes use the shared
            /// operation deadline and cache the server's actual confirmed value.
            /// Invalid type/value raises TypeError/ValueError; 0/negative fail.
            /// Server-specific upper bounds/normalization are decided by MySQL.
            /// Reliable same-value updates send no SQL after lifecycle/ownership
            /// checks. Closed/busy calls raise InterfaceError/InterfaceBusyError.
            fn set_net_read_timeout(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> { self.set_server_timeout(py, value, 0, "net_read_timeout", "connection.set_net_read_timeout") }
            /// Set MySQL SESSION net_write_timeout in positive whole seconds.
            /// Only int is accepted, excluding bool/None. A true change sends
            /// one SET and stores the server-confirmed value; closed/busy calls fail.
            /// Invalid type/value raises TypeError/ValueError; 0/negative fail.
            /// Server-specific upper bounds/normalization are decided by MySQL.
            /// Reliable same-value updates send no SQL after lifecycle/ownership
            /// checks. Closed/busy calls raise InterfaceError/InterfaceBusyError.
            fn set_net_write_timeout(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> { self.set_server_timeout(py, value, 1, "net_write_timeout", "connection.set_net_write_timeout") }
            /// Set MySQL SESSION wait_timeout using a positive int in whole
            /// seconds, excluding bool/None. A true change sends one SET, with
            /// actual server normalization retained. Closed/busy operations fail.
            /// Invalid type/value raises TypeError/ValueError; 0/negative fail.
            /// Server-specific upper bounds/normalization are decided by MySQL.
            /// Reliable same-value updates send no SQL after lifecycle/ownership
            /// checks. Closed/busy calls raise InterfaceError/InterfaceBusyError.
            fn set_wait_timeout(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> { self.set_server_timeout(py, value, 2, "wait_timeout", "connection.set_wait_timeout") }
            /// Set MySQL SESSION innodb_lock_wait_timeout using a positive
            /// whole-second int, excluding bool/None. Changes send one SET and
            /// retain actual confirmed server values; closed/busy operations fail.
            /// Invalid type/value raises TypeError/ValueError; 0/negative fail.
            /// Server-specific upper bounds/normalization are decided by MySQL.
            /// Reliable same-value updates send no SQL after lifecycle/ownership
            /// checks. Closed/busy calls raise InterfaceError/InterfaceBusyError.
            fn set_innodb_lock_wait_timeout(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> { self.set_server_timeout(py, value, 3, "innodb_lock_wait_timeout", "connection.set_innodb_lock_wait_timeout") }
            /// Send START TRANSACTION. Repeating this follows MySQL semantics,
            /// which may commit an existing transaction before opening another.
            fn begin(&self, py: Python<'_>) -> PyResult<()> { self.begin_impl(py) }
            /// Confirm COMMIT AND NO CHAIN NO RELEASE; never automatically retry.
            fn commit(&self, py: Python<'_>) -> PyResult<()> { self.commit_impl(py) }
            /// Confirm ROLLBACK AND NO CHAIN NO RELEASE; never infer prior commits.
            fn rollback(&self, py: Python<'_>) -> PyResult<()> { self.rollback_impl(py) }
            /// Actively send COM_PING without reconnecting or replaying SQL.
            fn ping(&self, py: Python<'_>) -> PyResult<bool> { self.ping_impl(py) }
            fn __enter__<'py>(slf: PyRef<'py, Self>, py: Python<'py>) -> PyResult<PyRef<'py, Self>> { Self::enter_context(slf, py) }
            fn __exit__(&self, py: Python<'_>, _typ: &Bound<'_, PyAny>, value: &Bound<'_, PyAny>, _traceback: &Bound<'_, PyAny>) -> PyResult<bool> { self.exit_context(py, value) }

        }, $($options)*);
        crate::async_connection::async_methods!(connection_api, $($options)*);
    }
}
connection_classes! {
    (decode_json,set_decode_json,"Default False. Row cursors return JSON text as str. True parses JSON fields into Python values. Malformed, incomplete or out-of-range JSON raises DataError without text fallback. TEXT is unaffected. All columnar cursors reject decode_json=True with NotSupportedError before sending SQL. Use decode_json=False for UTF-8 string columns or a row cursor for Python objects. SQL NULL remains None in rows and null in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_geometry,set_decode_geometry,"Default False returns GEOMETRY as bytes in rows and binary in columns. True returns a read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary> in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_vector,set_decode_vector,"Default False returns VECTOR as bytes in rows and binary in columns. True returns a read-only 1D numpy.ndarray[float32] in rows and checks NumPy before sending SQL. Columnar output uses Arrow list<float32> without requiring NumPy. Even for a columnar CALL, call_output_params uses row decoding and requires NumPy on first access to a native VECTOR output with decode_vector=True.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_set,set_decode_set,"Default False returns SET text. With True, row cursors return an ordered tuple[str, ...] and columnar cursors return ordered list[str] values (Arrow list<utf8>). An empty raw SET field yields () in rows or [] in columns. Only comma-delimited empty members are preserved. SQL NULL remains None in rows and null in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_bit,set_decode_bit,"Default False preserves exact BIT bytes including leading zeros (bytes in rows, binary in columns). True interprets BIT as unsigned big-endian integers (int in rows, uint64 in columnar output), never bool. Invalid BIT contents raise DataError. SQL NULL remains None in rows and null in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (use_decimal,set_use_decimal,"Default True returns exact decimal.Decimal values in rows. Exact columnar output requires reliable precision and scale and uses Decimal128 up to precision 38 or Decimal256 up to 76. Polars cannot represent Decimal256. False uses correctly rounded binary64 (float in rows, float64 in columns), potentially losing precision. Invalid or non-finite values raise DataError. SQL NULL remains None in rows and null in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (use_timedelta,set_use_timedelta,"Default True returns MySQL TIME as datetime.timedelta in rows or duration[us] in columnar output, including negative and multi-day durations. With False, rows return datetime.time, Arrow and pandas use time64[us], and Polars uses Time (nanosecond storage, microsecond input precision). In this mode, negative values and durations of at least 24 hours raise DataError. SQL NULL remains None in rows and null in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_text_strict,set_decode_text_strict,"Default True raises UnicodeDecodeError for invalid text bytes in rows. False preserves undecodable bytes in rows through surrogateescape without replacement characters. All columnar text must be valid UTF-8 after decoding. Invalid text raises a decoding error even with False, with no surrogateescape fallback. Use CAST(... AS BINARY) for raw bytes. Binary fields and input encoding are unaffected. SQL NULL remains None in rows and null in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
    (decode_date_strict,set_decode_date_strict,"Default True raises DataError for zero or unrepresentable DATE/DATETIME values. With False, row cursors return str for these dates. Text protocol preserves the received spelling. Binary protocol formats the components using the reported fractional precision (e.g. '0000-00-00 00:00:00.000000' at precision 6). Inconsistent precision or components outside the canonical display format raise DataError. Malformed wire values still raise protocol errors. Valid row values retain date/datetime types. All columnar cursors strictly validate calendar dates and raise DataError for zero or unrepresentable dates without string fallback. Use CAST(... AS CHAR) for text or CAST(... AS BINARY) for bytes. TIME follows use_timedelta. SQL NULL remains None in rows and null in columns.\n\nThis local default is copied only to new Cursors; existing Cursors and results do not change. Exact bool assignment only; other types raise TypeError. Reads and assignments send no SQL. Saved values remain readable after close, but assignment after close raises InterfaceError."),
}

/// Connect synchronously after strict boundary validation. Pass one ConnectOptions
/// positionally or configure by keyword; default TCP is 127.0.0.1:3306 with VERIFY_IDENTITY, while an
/// explicit Unix socket defaults to plain local transport. Initialization
/// confirms UTC, encoding, autocommit and server timeout values before return.
///
/// tcp_keepalive accepts exact int seconds from 1 through 32767 (default 60)
/// or None to disable TCP probes. The interval is 10 seconds with the OS retry count.
/// Omit tcp_keepalive for Unix sockets.
///
/// The four client timeouts accept exact positive int/float seconds or None,
/// excluding bool and numeric subclasses, with nearest nanosecond rounding
/// (ties-to-even) and a 1ns minimum. Server timeouts accept exact positive int
/// seconds or None. Type/value errors raise TypeError/ValueError.
/// Client connect_timeout defaults to 10 and
/// covers this entire call; None disables that limit. Client read_timeout and
/// write_timeout default to None and bound network waits without progress.
/// Client operation_timeout defaults to None and bounds each later complete
/// command, not buffered fetching or user transaction-block code. Expiry does
/// not establish server cancellation and grants no new network-cleanup grace.
///
/// MySQL server-side SESSION net_read_timeout (upload), net_write_timeout
/// (download), wait_timeout (idle) and innodb_lock_wait_timeout (InnoDB row lock)
/// all default to None: preserve the server setting, then confirm its actual
/// value. Supplied values are applied during initialization; MySQL decides any
/// version-specific upper limit or normalization. Later remote changes use
/// explicit set_* methods; three local runtime timeouts use property assignment.
///
/// multi_statements defaults to True and requires an exact bool; later changes
/// use set_multi_statements(). local_infile defaults to False and requires an
/// exact bool. An upload also needs an explicit load_local source; a server-supplied filename never authorizes a local file by itself.
///
/// compression accepts an algorithm CSV str, list[str], tuple[str, ...], a
/// reusable Compression configuration, or None to disable compression. Shorthand
/// zstd uses level 3; a different level requires Compression. Uncompressed
/// fallback is allowed only when explicitly listed. This does not weaken TLS.
/// Connection.compression reports an independent snapshot of the actual
/// negotiated compression, or None when no compression is active.
///
/// Explicit utf8mb3 selects BMP-only UTF-8; utf8 and utf-8 still select utf8mb4.
/// Binary parameter and result roles remain binary regardless of this charset.
///
/// init_sql accepts None, one nonempty SQL str, or a finite list/tuple of nonempty
/// SQL str. It runs after normal initialization under the original connect
/// deadline. Each statement and all its results are processed and discarded;
/// strings are not split at semicolons. Confirmed final settings and transaction
/// state are retained without an automatic commit or rollback. Required final
/// UTC/session conditions still apply. Failure stops later steps and does not
/// undo effects that were already committed.
///
/// server_public_key is an explicitly trusted RSA SubjectPublicKeyInfo PEM
/// source. str and PathLike values are paths; top-level bytes are PEM contents,
/// even if they look like a filename. A PathLike returning bytes remains a path.
/// None supplies no key. Invalid explicit material fails preparation even when
/// TLS or fast authentication would not use it. No content guessing, DER/PKCS#1
/// conversion or automatic network key fetching occurs. This key does not
/// encrypt later SQL/results or independently verify the server's identity.
/// The old server_public_key_path keyword is no longer accepted; use
/// server_public_key instead. See SSL and Compression for their configuration
/// contracts, and Connection.tls_info for actual negotiated TLS facts.
///
/// decode_geometry and decode_vector accept exact bool values copied to new cursors.
/// Default False returns GEOMETRY as bytes in rows and binary in columns. True returns a read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary> in columns.
/// Default False returns VECTOR as bytes in rows and binary in columns. True returns a read-only 1D numpy.ndarray[float32] in rows and checks NumPy before sending SQL. Columnar output uses Arrow list<float32> without requiring NumPy.
#[pyfunction]
#[pyo3(pass_module,signature=(*args, **kwargs),text_signature="(options=..., /, *, user=..., password=None, host='127.0.0.1', port=3306, database=None, unix_socket=None, ssl=None, server_public_key=None, compression=None, multi_statements=True, local_infile=False, charset=None, collation=None, autocommit=True, sql_mode=None, init_sql=None, connect_timeout=10, read_timeout=None, write_timeout=None, operation_timeout=None, tcp_keepalive=60, net_read_timeout=None, net_write_timeout=None, wait_timeout=None, innodb_lock_wait_timeout=None, decode_json=False, decode_geometry=False, decode_vector=False, decode_set=False, decode_bit=False, use_decimal=True, use_timedelta=True, decode_text_strict=True, decode_date_strict=True, max_allowed_packet='64MB', max_received_packet='64MB', result_memory_limit='256MB', total_result_memory_limit='512MB', statement_cache_size=64)")]
pub(crate) fn connect<'py>(
    module: &Bound<'py, PyModule>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, pyo3::types::PyDict>>,
) -> PyResult<Connection> {
    let py = module.py();
    let started = Instant::now();
    if !args.is_empty() {
        if args.len() != 1 || kwargs.is_some_and(|kw| !kw.is_empty()) {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "connect() accepts one positional ConnectOptions or keyword arguments",
            ));
        }
        let value = args.get_item(0)?;
        let options = value
            .cast::<ConnectOptions>()
            .map_err(|_| {
                errors::builtin_message::<PyTypeError>(
                    py,
                    "connect() requires a positional ConnectOptions instance",
                )
            })?
            .get();
        let (connection, _) = configured(module, options, started, None, None)?;
        connection.facts(py)?.mark_standalone();
        return Ok(connection);
    }
    let parsed = RawConnectArgs::from_kwargs(py, kwargs, "connect")?
        .parse(py, ParseMode::DirectConnect(started))?;
    let input = parsed.inputs;
    let password = match input.password {
        Some(secret) => Arc::try_unwrap(secret)
            .map_err(|_| errors::internal_state(py, "shared direct credentials"))?,
        None => Zeroizing::new(Vec::new()),
    };
    let params = ConnectParams {
        endpoint: input.endpoint,
        user: input.user,
        password,
        database: input.database,
        tls: parsed.direct_tls,
        server_public_key: parsed.raw_key,
        compression: input.compression.unwrap_or_default(),
        multi_statements: input.multi_statements,
        local_infile: input.local_infile,
        connect_timeout: input.timeouts.connect,
        read_timeout: input.timeouts.read,
        write_timeout: input.timeouts.write,
        max_send: input.limits.max_allowed_packet,
        max_receive: input.limits.max_received_packet,
    };
    let init = InitOptions {
        encoding: input.encoding,
        autocommit: input.autocommit,
        sql_mode: input.sql_mode,
        server_timeouts: input.server_timeouts,
        result_memory_limit: input.limits.result_memory_limit,
    };
    let tcp_keepalive = params.endpoint.tcp_keepalive();
    let unix = matches!(params.endpoint, Endpoint::Unix(_));
    let establish = py.detach(|| Establish::with_budget(params, parsed.budget));
    let (connection, _) = establish_connection(
        module,
        Initialize::new(
            establish.map_err(|e| errors::at(py, errors::establish(py, e), "connect"))?,
            init,
        ),
        SessionSettings {
            tcp_keepalive,
            policy: &input.tls_policy,
            timeouts: input.timeouts,
            decode: input.decode,
            limits: input.limits,
            init_sql: &input.init_sql,
        },
        parsed.diagnostic_name.as_deref(),
        unix,
    )?;
    connection.facts(py)?.mark_standalone();
    Ok(connection)
}
pub(crate) fn init_options(
    py: Python<'_>,
    input: &sqlaero_core::config::connect::ConnectInputs,
) -> PyResult<InitOptions> {
    let mut server_timeouts = [None, None, None, None];
    for (dest, source) in server_timeouts.iter_mut().zip(&input.server_timeouts) {
        *dest = copy_timeout(py, source.as_ref())?;
    }
    Ok(InitOptions {
        encoding: input.encoding,
        autocommit: input.autocommit,
        sql_mode: input
            .sql_mode
            .as_deref()
            .map(|s| crate::py_util::copy_str(py, s))
            .transpose()?,
        server_timeouts,
        result_memory_limit: input.limits.result_memory_limit,
    })
}
pub(crate) fn tls_name(
    py: Python<'_>,
    target: &sqlaero_core::transport::tls::TlsTarget,
) -> PyResult<rustls_pki_types::ServerName<'static>> {
    Ok(match &target.name {
        rustls_pki_types::ServerName::IpAddress(ip) => rustls_pki_types::ServerName::IpAddress(*ip),
        name => {
            rustls_pki_types::ServerName::try_from(crate::py_util::copy_str(py, &name.to_str())?)
                .map_err(|_| errors::internal_state(py, "invalid frozen TLS identity"))?
        }
    })
}
pub(crate) fn connect_params(
    py: Python<'_>,
    input: &sqlaero_core::config::connect::ConnectInputs,
    tls: Option<sqlaero_core::session::connect::ConnectTls>,
) -> PyResult<ConnectParams> {
    let timeouts = input.timeouts;
    let mut password = Zeroizing::new(Vec::new());
    if let Some(secret) = &input.password {
        password
            .try_reserve_exact(secret.len() + 1)
            .map_err(|_| errors::memory_error(py))?;
        password.extend_from_slice(secret);
    }
    Ok(ConnectParams {
        endpoint: input
            .endpoint
            .try_clone()
            .map_err(|_| errors::memory_error(py))?,
        user: crate::py_util::copy_str(py, &input.user)?,
        password,
        database: input
            .database
            .as_deref()
            .map(|s| crate::py_util::copy_str(py, s))
            .transpose()?,
        tls,
        server_public_key: None,
        compression: input.compression.unwrap_or_default(),
        multi_statements: input.multi_statements,
        local_infile: input.local_infile,
        connect_timeout: timeouts.connect,
        read_timeout: timeouts.read,
        write_timeout: timeouts.write,
        max_send: input.limits.max_allowed_packet,
        max_receive: input.limits.max_received_packet,
    })
}
pub(crate) fn configured(
    module: &Bound<'_, PyModule>,
    options: &ConnectOptions,
    started: Instant,
    outer: Option<&IoBudget>,
    reset: Option<sqlaero_core::session::shared::Physical>,
) -> Result<(Connection, IoBudget), OpError> {
    let py = module.py();
    let config = &options.config;
    let input = config.inputs();
    let timeouts = input.timeouts;
    let mut budget = IoBudget::starting_at(
        started,
        TimeoutKind::Connect,
        timeouts.connect,
        timeouts.read,
        timeouts.write,
    );
    if let Some(limit) = outer {
        budget
            .cap_total(limit)
            .map_err(|e| errors::timeout(py, e))?;
    }
    let unix = matches!(input.endpoint, Endpoint::Unix(_));
    let init = init_options(py, input)?;
    let setup = if let Some(physical) = reset {
        Initialize::reset(
            physical,
            init,
            input.database.as_deref().map(str::as_bytes),
            budget,
        )
        .map_err(|e| errors::initialize(py, e))?
    } else {
        let client = py
            .detach(|| input.tls_policy.resolve_client_config(unix))
            .map_err(|e| config::tls_config_error(py, e))?;
        let (minimum, maximum) = input.tls_policy.versions();
        let tls = if let Some(target) = config.tls_target() {
            let name = tls_name(py, target)?;
            Some(sqlaero_core::session::connect::ConnectTls {
                minimum,
                maximum,
                name,
                config: client
                    .ok_or_else(|| errors::internal_state(py, "missing TLS configuration"))?,
            })
        } else {
            None
        };
        OpError::check(py, &budget).map_err(|error| error.at(py, "connect"))?;
        let params = connect_params(py, input, tls)?;
        let key = input.server_public_key.clone();
        let establish = py.detach(|| Establish::with_prepared_key(params, budget, key));
        Initialize::new(
            establish.map_err(|e| errors::at(py, errors::establish(py, e), "connect"))?,
            init,
        )
    };
    establish_connection(
        module,
        setup,
        SessionSettings {
            tcp_keepalive: input.endpoint.tcp_keepalive(),
            policy: &input.tls_policy,
            timeouts: input.timeouts,
            decode: input.decode,
            limits: input.limits,
            init_sql: &input.init_sql,
        },
        config
            .tls_target()
            .and_then(|v| v.diagnostic_name.as_deref()),
        unix,
    )
}
/// Borrow only the facts needed after the handshake takes ownership of credentials.
pub(crate) struct SessionSettings<'a> {
    pub(crate) tcp_keepalive: Option<u16>,
    pub(crate) policy: &'a sqlaero_core::transport::tls::TlsPolicy,
    pub(crate) timeouts: ClientTimeouts,
    pub(crate) decode: Options,
    pub(crate) limits: sqlaero_core::config::connect::PacketAndMemoryLimits,
    pub(crate) init_sql: &'a [String],
}

fn establish_connection(
    module: &Bound<'_, PyModule>,
    mut initialize: Initialize,
    input: SessionSettings<'_>,
    diagnostic_name: Option<&str>,
    unix: bool,
) -> Result<(Connection, IoBudget), OpError> {
    let py = module.py();
    let user_initialization = input.init_sql;
    let total_limit = input.limits.total_result_memory_limit;
    let ready = loop {
        match py
            .detach(|| initialize.advance())
            .map_err(|error| errors::at(py, errors::initialize(py, error), "connect"))?
        {
            ControlStep::Ready(value) => break value,
            ControlStep::Control => py.check_signals().map_err(OpError::Signal)?,
        }
    };
    let (native, mut budget) = NativeConnection::with_retained_budget(ready, total_limit);
    let connection = wrap(module, native, &input, diagnostic_name, unix)?;
    if !user_initialization.is_empty()
        && let Err(primary) = connection.initialize_sql(py, user_initialization, &mut budget)
    {
        connection.native.retire();
        return Err(primary.at(py, "connect"));
    }
    Ok((connection, budget))
}

pub(crate) fn checkout(
    module: &Bound<'_, PyModule>,
    options: &ConnectOptions,
    physical: sqlaero_core::session::shared::PhysicalSession,
) -> PyResult<Connection> {
    let config = &options.config;
    let input = config.inputs();
    wrap(
        module,
        NativeConnection::from_physical(physical, input.limits.total_result_memory_limit),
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
            .and_then(|v| v.diagnostic_name.as_deref()),
        matches!(input.endpoint, Endpoint::Unix(_)),
    )
}
fn wrap(
    module: &Bound<'_, PyModule>,
    native: NativeConnection,
    input: &SessionSettings<'_>,
    diagnostic_name: Option<&str>,
    unix: bool,
) -> PyResult<Connection> {
    Ok(Connection {
        checkout: Mutex::new(None),
        state: wrap_state(module, native, input, diagnostic_name, unix)?,
    })
}
pub(crate) fn wrap_state(
    module: &Bound<'_, PyModule>,
    native: NativeConnection,
    input: &SessionSettings<'_>,
    diagnostic_name: Option<&str>,
    unix: bool,
) -> PyResult<ConnectionState> {
    let py = module.py();
    let lease = native.try_command().map_err(|e| errors::access(py, e))?;
    let wire = lease.info().map_err(|e| errors::access(py, e))?;
    let selected = input.policy;
    let options = input.decode;
    let max_send = wire.max_send;
    let max_receive = input.limits.max_received_packet;
    let result_limit = input.limits.result_memory_limit;
    let total_limit = input.limits.total_result_memory_limit;

    let compression_snapshot = wire.channel.compression_options();
    let local_infile = wire
        .capabilities
        .contains(sqlaero_core::protocol::CapabilityFlags::CLIENT_LOCAL_FILES);
    let tls_snapshot = wire
        .channel
        .tls_session()
        .map(|session| {
            sqlaero_core::transport::tls::info::Snapshot::capture(
                session,
                selected.resolved_mode(unix),
                selected.versions().0,
                selected.versions().1,
                diagnostic_name,
            )
            .map(Arc::new)
            .map_err(|error| match error {
                sqlaero_core::transport::tls::info::SnapshotError::Allocation(_) => {
                    errors::memory_error(py)
                }
                error => errors::client_format(
                    py,
                    ClientErrorCode::InternalState,
                    format_args!("Cannot preserve TLS handshake facts: {error}"),
                ),
            })
        })
        .transpose()?;
    let types = ScalarTypes::from_module(module)?.unbind();
    drop(lease);
    let state = ConnectionState {
        origin_pid: std::process::id(),
        scheduled: AtomicBool::new(false),
        native: Arc::new(native),
        tcp_keepalive: input.tcp_keepalive,
        runtime: Mutex::new(Runtime {
            timeouts: input.timeouts,
            options,
        }),
        types,
        result_limit,
        configured_send: input.limits.max_allowed_packet,
        max_send,
        max_receive,
        total_result_limit: total_limit,
        statement_cache_size: input.limits.statement_cache_size,
        tls_snapshot,
        tls_info_value: OnceLock::new(),
        compression_snapshot,
        compression_value: OnceLock::new(),
        local_infile,
        call_slots: OnceLock::new(),
        transaction_scope: Arc::new(AtomicBool::new(false)),
    };
    Ok(state)
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sqlaero_core::charset;
    use sqlaero_core::{
        protocol::{CapabilityFlags, StatusFlags, auth::AuthPath},
        session::{
            connect::{Authenticated, ServerMetadata},
            initialize::{Confirmed, Ready},
        },
        transport::{channel::Channel, socket::Transport},
    };
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    pub(crate) fn connected_pair(py: Python<'_>) -> (Py<Connection>, TcpStream) {
        connected_pair_with_limit(py, 4096)
    }
    pub(crate) fn connected_pair_with_limit(
        py: Python<'_>,
        result_limit: usize,
    ) -> (Py<Connection>, TcpStream) {
        connected_pair_with_limits(py, result_limit, result_limit, 1024)
    }

    pub(crate) fn connected_pair_with_limits(
        py: Python<'_>,
        result_limit: usize,
        total_result_limit: usize,
        max_receive: usize,
    ) -> (Py<Connection>, TcpStream) {
        let timeout = Some(Duration::from_secs(2));
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let transport = Transport::tcp(listener.local_addr().unwrap()).unwrap();
        let peer = listener.accept().unwrap().0;
        peer.set_read_timeout(timeout).unwrap();
        let max_send = 1024;
        let ready = Ready {
            cache: Default::default(),
            delivery: None,
            transport: Authenticated {
                channel: Channel::new(transport, false),
                capabilities: CapabilityFlags::empty(),
                metadata: ServerMetadata {
                    version: "8.4.0".into(),
                    version_tuple: (8, 4, 0),
                    connection_id: 1,
                    status: StatusFlags::empty(),
                    auth_path: AuthPath::Direct,
                },
                budget: IoBudget::new(TimeoutKind::Operation, timeout, timeout, timeout),
                max_send,
                max_receive,
            },
            confirmed: Confirmed {
                status: StatusFlags::empty(),
                database: None,
                time_zone: "+00:00".into(),
                sql_mode: String::new(),
                encoding: charset::resolve(None, None).unwrap(),
                server_timeouts: [1; 4],
                server_packet_limit: max_send,
            },
        };
        let state = ConnectionState {
            origin_pid: std::process::id(),
            scheduled: AtomicBool::new(false),
            native: Arc::new(NativeConnection::with_result_limit(
                ready,
                total_result_limit,
            )),
            runtime: Mutex::new(Runtime {
                timeouts: ClientTimeouts {
                    connect: timeout,
                    read: timeout,
                    write: timeout,
                    operation: timeout,
                },
                options: Options::default(),
            }),
            types: Py::new(py, ScalarTypes::new(py).unwrap()).unwrap(),
            result_limit,
            configured_send: max_send,
            max_send,
            max_receive,
            total_result_limit,
            statement_cache_size: 64,
            tcp_keepalive: None,
            tls_snapshot: None,
            tls_info_value: OnceLock::new(),
            compression_snapshot: None,
            compression_value: OnceLock::new(),
            local_infile: false,
            call_slots: OnceLock::new(),
            transaction_scope: Arc::new(AtomicBool::new(false)),
        };
        let connection = Connection {
            state,
            checkout: Mutex::new(None),
        };
        (Py::new(py, connection).unwrap(), peer)
    }
}
