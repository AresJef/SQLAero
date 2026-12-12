//! Session initialization under the original connection deadline.

use super::connect::{Authenticated, ConnectError, Establish};
use super::query::{Query, QueryError};
use super::state::try_owned_str;
use crate::bind::writer;
use crate::charset::{self, CatalogError, Resolved};
use crate::protocol::framing::WireError;
use crate::result::text::{Buffered, Response};
use crate::transport::channel::Step;
use mysql_common::constants::StatusFlags;
use sqlaero_transcode::{
    integer::{DecimalDigits, Error as IntegerError},
    number::IntegerBuffer,
};
use std::num::NonZeroU128;

macro_rules! timeout_columns {
    ($($name:literal),+ $(,)?) => {
        pub(crate) const TIMEOUT_NAMES: [&str; 4] = [$($name),+];
        pub(crate) const TRACKED: &str = concat!(
            "autocommit,time_zone,sql_mode,character_set_client,character_set_connection,character_set_results,collation_connection",
            $(",", $name,)+
        );
        const CONFIRM: &[u8] = concat!(
            "SELECT @@SESSION.autocommit,@@SESSION.time_zone,@@SESSION.sql_mode,@@SESSION.character_set_client,@@SESSION.character_set_connection,@@SESSION.character_set_results,@@SESSION.collation_connection",
            $(",@@SESSION.", $name,)+
            ",@@SESSION.max_allowed_packet",
        ).as_bytes();
    };
}
timeout_columns!(
    "net_read_timeout",
    "net_write_timeout",
    "wait_timeout",
    "innodb_lock_wait_timeout",
);

const CONFIRM_TIMEOUT_FIRST: usize = 7;
const CONFIRM_PACKET_COLUMN: usize = CONFIRM_TIMEOUT_FIRST + TIMEOUT_NAMES.len();

pub(crate) fn read_timeouts<E>(
    first: usize,
    mut number: impl FnMut(usize) -> Result<u64, E>,
) -> Result<[u64; TIMEOUT_NAMES.len()], E> {
    let mut values = [0; TIMEOUT_NAMES.len()];
    for (index, value) in values.iter_mut().enumerate() {
        *value = number(first + index)?;
    }
    Ok(values)
}

/// Exact positive seconds supplied for a server-side timeout.
pub struct ServerTimeout(TimeoutMagnitude);

enum TimeoutMagnitude {
    Small(NonZeroU128),
    Large(Vec<u32>),
}

impl ServerTimeout {
    /// Store a positive native-width timeout without allocating.
    #[must_use]
    pub fn new(value: NonZeroU128) -> Self {
        Self(TimeoutMagnitude::Small(value))
    }

    /// Take ownership of a previously allocated little-endian magnitude.
    ///
    /// # Errors
    /// Rejects zero and noncanonical magnitudes with leading zero words.
    pub fn from_words(words: Vec<u32>) -> Result<Self, WireError> {
        if words.last().is_none_or(|word| *word == 0) {
            return Err(WireError::Malformed(
                "invalid positive server timeout magnitude",
            ));
        }
        Ok(Self(TimeoutMagnitude::Large(words)))
    }

    /// Minimum decimal width plus the command prefix, including COM_QUERY.
    ///
    /// # Errors
    /// Returns a logical request limit error if the value cannot fit.
    pub fn check_width(bits: usize, prefix: usize, limit: usize) -> Result<(), WireError> {
        // 2^(b - 1) is a lower bound. Round log2(10) upward so a
        // boundary value is never rejected by the estimate alone.
        let digits =
            bits.saturating_sub(1) as u128 * 1_000_000_000_000_000 / 3_321_928_094_887_363 + 1;
        check_timeout_length(prefix, usize::try_from(digits).unwrap_or(usize::MAX), limit)
    }
}

/// Already validated session configuration. Server timeout integers are not
/// narrowed to a platform-specific server range; MySQL decides their validity.
pub struct Options {
    /// One resolved supported charset/collation pair.
    pub encoding: Resolved,
    /// Initial autocommit selection.
    pub autocommit: bool,
    /// None preserves the actual server default; an empty string clears it.
    pub sql_mode: Option<String>,
    /// Optional positive server-side whole-second values in TIMEOUT_NAMES order.
    pub server_timeouts: [Option<ServerTimeout>; 4],
    /// Native result assembly limit, also applied to internal confirmation rows.
    pub result_memory_limit: usize,
}

/// Fully confirmed initialization values, ready to move into the live session
/// authority. No requested value is substituted for an actual server value.
pub struct Confirmed {
    /// Actual final protocol flags.
    pub status: StatusFlags,
    /// Actual selected database, read in the UTF-8 authentication context.
    pub database: Option<String>,
    /// Actual session time-zone token; initialization requires +00:00.
    pub time_zone: String,
    /// Actual server-normalized SQL mode.
    pub sql_mode: String,
    /// Actual initial encoding selection.
    pub encoding: Resolved,
    /// Actual four server-side timeout values, after clamping or normalization.
    pub server_timeouts: [u64; 4],
    /// Actual server receive limit, used with the client's send limit.
    pub server_packet_limit: usize,
}

/// A Ready native session, retaining the original authenticated transport.
pub struct Ready {
    /// Native channel, capabilities and immutable server metadata.
    pub transport: Authenticated,
    /// Confirmed session facts, not a second independent cache.
    pub confirmed: Confirmed,
}

/// Preparation, server or confirmation failure during connection initialization.
#[derive(Debug, thiserror::Error)]
pub enum InitializeError {
    /// Authentication or transport establishment failed.
    #[error(transparent)]
    Connect(#[from] ConnectError),
    /// A real internal command failed.
    #[error(transparent)]
    Query(#[from] QueryError),
    /// Request bytes or returned fields were malformed.
    #[error(transparent)]
    Wire(#[from] WireError),
    /// Actual returned encoding identities did not belong to the static catalog.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// A required initialization fact was not established.
    #[error("session initialization could not confirm {0}")]
    Confirmation(&'static str),
}

enum Phase {
    Authenticate,
    Probe,
    BuildSettings,
    Apply,
    Confirm,
    Finished,
}

/// Concrete connection initialization. The first small read learns the server
/// packet bound before a configurable SET is built. All assignments are then
/// combined, and required actual values are confirmed in one final read.
pub struct Initialize {
    establish: Option<Establish>,
    authenticated: Option<Authenticated>,
    options: Options,
    phase: Phase,
    query: Option<Query>,
    settings: Option<SettingsBuilder>,
    maximum: usize,
    database: Option<String>,
}

impl Initialize {
    /// Continue from the existing establishment job; no new timeout is created.
    #[must_use]
    pub fn new(establish: Establish, options: Options) -> Self {
        Self {
            establish: Some(establish),
            authenticated: None,
            options,
            phase: Phase::Authenticate,
            query: None,
            settings: None,
            maximum: 0,
            database: None,
        }
    }

    /// Advance until a Ready native session or a host signal-check boundary.
    ///
    /// # Errors
    /// Returns actual authentication, request, server, resource or confirmation
    /// failures. The original connect deadline covers all three internal commands.
    pub fn advance(&mut self) -> Result<Step<Ready>, InitializeError> {
        let result = self.advance_inner();
        if result.is_err() {
            self.phase = Phase::Finished;
            self.query = None;
            self.settings = None;
            self.authenticated = None;
            self.establish = None;
        }
        result
    }

    fn advance_inner(&mut self) -> Result<Step<Ready>, InitializeError> {
        loop {
            if matches!(self.phase, Phase::Authenticate) {
                let establish = self
                    .establish
                    .as_mut()
                    .ok_or(InitializeError::Confirmation("authentication state"))?;
                match establish.advance()? {
                    Step::Control => return Ok(Step::Control),
                    Step::Wait(_) => {
                        return Err(InitializeError::Confirmation("authentication continuation"));
                    }
                    Step::Ready(authenticated) => {
                        self.authenticated = Some(authenticated);
                        self.establish = None;
                        self.phase = Phase::Probe;
                        self.prepare_query(b"SELECT @@SESSION.max_allowed_packet,DATABASE()")?;
                    }
                }
            }
            if matches!(self.phase, Phase::Finished) {
                return Err(InitializeError::Confirmation(
                    "initialization already consumed",
                ));
            }
            let connection = self
                .authenticated
                .as_mut()
                .ok_or(InitializeError::Confirmation("authenticated transport"))?;
            if matches!(self.phase, Phase::BuildSettings) {
                connection.budget.check().map_err(ConnectError::from)?;
                let limit = connection.max_send.min(self.maximum);
                let settings = self
                    .settings
                    .as_mut()
                    .ok_or(InitializeError::Confirmation("settings builder"))?;
                let step = settings.step(&mut self.options, limit)?;
                connection.budget.check().map_err(ConnectError::from)?;
                let Step::Ready(request) = step else {
                    return Ok(Step::Control);
                };
                self.settings = None;
                self.prepare_owned_query(request)?;
                self.phase = Phase::Apply;
                continue;
            }
            let query = self
                .query
                .as_mut()
                .ok_or(InitializeError::Confirmation("internal query"))?;
            let response = match query.advance(&mut connection.channel, &mut connection.budget)? {
                Step::Ready(response) => response,
                Step::Control => return Ok(Step::Control),
                Step::Wait(_) => return Err(InitializeError::Confirmation("query continuation")),
            };
            if !query.is_finished() {
                return Err(InitializeError::Confirmation(
                    "one result for an internal initialization command",
                ));
            }
            self.query = None;
            match self.phase {
                Phase::Probe => {
                    let rows = one_row(response, 2)?;
                    self.maximum = packet_limit(&rows, 0)?;
                    self.database = value(&rows, 1)?
                        .map(std::str::from_utf8)
                        .transpose()
                        .map_err(|_| {
                            InitializeError::Confirmation("database text in the handshake charset")
                        })?
                        .map(try_owned_str)
                        .transpose()?;
                    let limit = connection.max_send.min(self.maximum);
                    self.settings = Some(SettingsBuilder::new(&self.options, limit)?);
                    self.phase = Phase::BuildSettings;
                }
                Phase::Apply => {
                    if !matches!(response, Response::Command(_)) {
                        return Err(InitializeError::Confirmation("SET completion"));
                    }
                    self.phase = Phase::Confirm;
                    self.prepare_query(CONFIRM)?;
                }
                Phase::Confirm => {
                    let rows = one_row(response, CONFIRM_PACKET_COLUMN + 1)?;
                    let client = text(&rows, 3)?;
                    let connection_charset = text(&rows, 4)?;
                    let results = text(&rows, 5)?;
                    let collation = text(&rows, 6)?;
                    let encoding = charset::resolve(Some(client), Some(collation))?;
                    if client != connection_charset
                        || client != results
                        || encoding.charset.name != self.options.encoding.charset.name
                        || encoding.collation.name != self.options.encoding.collation.name
                    {
                        return Err(InitializeError::Confirmation(
                            "requested charset/collation and all three encoding roles",
                        ));
                    }
                    let zone = try_owned_str(text(&rows, 1)?)?;
                    if zone != "+00:00" {
                        return Err(InitializeError::Confirmation("UTC session time zone"));
                    }
                    let auto = number(&rows, 0)?;
                    if auto != u64::from(self.options.autocommit) {
                        return Err(InitializeError::Confirmation("autocommit"));
                    }
                    let status = rows.completion.status_flags();
                    if status.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT)
                        != self.options.autocommit
                    {
                        return Err(InitializeError::Confirmation("protocol autocommit status"));
                    }
                    let confirmed = Confirmed {
                        status,
                        database: self.database.take(),
                        time_zone: zone,
                        sql_mode: try_owned_str(text(&rows, 2)?)?,
                        encoding,
                        server_timeouts: read_timeouts(CONFIRM_TIMEOUT_FIRST, |index| {
                            number(&rows, index)
                        })?,
                        server_packet_limit: packet_limit(&rows, CONFIRM_PACKET_COLUMN)?,
                    };
                    connection.budget.check().map_err(ConnectError::from)?;
                    self.phase = Phase::Finished;
                    return Ok(Step::Ready(Ready {
                        transport: self
                            .authenticated
                            .take()
                            .ok_or(InitializeError::Confirmation("ready transport"))?,
                        confirmed,
                    }));
                }
                _ => return Err(InitializeError::Confirmation("initialization phase")),
            }
        }
    }

    fn prepare_query(&mut self, sql: &[u8]) -> Result<(), InitializeError> {
        let (_, limit) = self.query_context()?;
        let mut request = Vec::new();
        writer::reserve(&mut request, sql.len().saturating_add(1), limit)?;
        request.push(3);
        request.extend_from_slice(sql);
        self.prepare_owned_query(request)
    }

    fn query_context(&self) -> Result<(&Authenticated, usize), InitializeError> {
        let connection = self
            .authenticated
            .as_ref()
            .ok_or(InitializeError::Confirmation("authenticated transport"))?;
        let limit = if self.maximum == 0 {
            connection.max_send
        } else {
            connection.max_send.min(self.maximum)
        };
        Ok((connection, limit))
    }

    fn prepare_owned_query(&mut self, request: Vec<u8>) -> Result<(), InitializeError> {
        let (connection, limit) = self.query_context()?;
        self.query = Some(Query::new(
            request,
            connection.capabilities,
            limit,
            connection.max_receive,
            self.options.result_memory_limit,
        )?);
        Ok(())
    }
}

fn settings_prefix(options: &Options, limit: usize) -> Result<Vec<u8>, WireError> {
    let mut sql = Vec::new();
    writer::append(
        &mut sql,
        b"\x03SET SESSION session_track_system_variables=",
        limit,
    )?;
    writer::binary(&mut sql, TRACKED.as_bytes(), limit)?;
    writer::append(
        &mut sql,
        b",session_track_schema=ON,session_track_state_change=ON,time_zone=",
        limit,
    )?;
    writer::binary(&mut sql, b"+00:00", limit)?;
    writer::append(
        &mut sql,
        if options.autocommit {
            b",autocommit=1"
        } else {
            b",autocommit=0"
        },
        limit,
    )?;
    for name in [
        "character_set_client",
        "character_set_connection",
        "character_set_results",
    ] {
        writer::append(&mut sql, b",", limit)?;
        writer::append(&mut sql, name.as_bytes(), limit)?;
        writer::append(&mut sql, b"=", limit)?;
        writer::binary(&mut sql, options.encoding.charset.name.as_bytes(), limit)?;
    }
    writer::append(&mut sql, b",collation_connection=", limit)?;
    writer::binary(&mut sql, options.encoding.collation.name.as_bytes(), limit)?;
    if let Some(mode) = &options.sql_mode {
        writer::append(&mut sql, b",sql_mode=", limit)?;
        writer::binary_start(&mut sql, mode.len(), limit)?;
    }
    Ok(sql)
}

const MODE_WINDOW: usize = 16_384;

struct SettingsBuilder {
    sql: Vec<u8>,
    mode_offset: usize,
    next: usize,
    timeout: Option<WideTimeout>,
}

impl SettingsBuilder {
    fn new(options: &Options, limit: usize) -> Result<Self, WireError> {
        Ok(Self {
            sql: settings_prefix(options, limit)?,
            mode_offset: 0,
            next: 0,
            timeout: None,
        })
    }

    fn step(&mut self, options: &mut Options, limit: usize) -> Result<Step<Vec<u8>>, WireError> {
        if let Some(mode) = &options.sql_mode {
            let remaining = &mode.as_bytes()[self.mode_offset..];
            let length = remaining.len().min(MODE_WINDOW);
            writer::binary_fragment(&mut self.sql, &remaining[..length], limit)?;
            self.mode_offset += length;
            if self.mode_offset < mode.len() {
                return Ok(Step::Control);
            }
            writer::binary_end(&mut self.sql, limit)?;
            options.sql_mode = None;
        }
        loop {
            if let Some(timeout) = &mut self.timeout {
                if !timeout.step(&mut self.sql, limit)? {
                    return Ok(Step::Control);
                }
                self.timeout = None;
            }
            let Some(name) = TIMEOUT_NAMES.get(self.next) else {
                return Ok(Step::Ready(std::mem::take(&mut self.sql)));
            };
            let value = options.server_timeouts[self.next].take();
            self.next += 1;
            let Some(ServerTimeout(value)) = value else {
                continue;
            };
            writer::append(&mut self.sql, b",", limit)?;
            writer::append(&mut self.sql, name.as_bytes(), limit)?;
            writer::append(&mut self.sql, b"=", limit)?;
            match value {
                TimeoutMagnitude::Small(value) => {
                    let mut buffer = IntegerBuffer::new();
                    writer::append(&mut self.sql, buffer.format(value.get()).as_bytes(), limit)?;
                }
                TimeoutMagnitude::Large(words) => {
                    self.timeout = Some(WideTimeout::new(words, self.sql.len(), limit)?);
                }
            }
        }
    }
}

// Work is measured in reduction digit operations or rendered groups.
const TIMEOUT_WORK: usize = 16_384;

struct WideTimeout {
    conversion: DecimalDigits<'static>,
    // Includes the command byte even when the caller stores only SQL.
    prefix: usize,
    rendered: usize,
}

impl WideTimeout {
    fn new(words: Vec<u32>, prefix: usize, limit: usize) -> Result<Self, WireError> {
        let (high, rest) = words
            .split_last()
            .ok_or(WireError::Malformed("missing timeout words"))?;
        let bits = rest
            .len()
            .checked_mul(32)
            .and_then(|bits| bits.checked_add((32 - high.leading_zeros()) as usize))
            .ok_or(WireError::Malformed("invalid server timeout width"))?;
        ServerTimeout::check_width(bits, prefix, limit)?;
        Ok(Self {
            conversion: DecimalDigits::from_words(words).map_err(integer_error)?,
            prefix,
            rendered: 0,
        })
    }

    fn step(&mut self, sql: &mut Vec<u8>, limit: usize) -> Result<bool, WireError> {
        let Some(groups) = self.conversion.groups() else {
            self.conversion.step(TIMEOUT_WORK).map_err(integer_error)?;
            return Ok(false);
        };
        let mut buffer = IntegerBuffer::new();
        if self.rendered == 0 {
            let (first, rest) = groups
                .split_last()
                .ok_or(WireError::Malformed("missing server timeout digits"))?;
            let head = buffer.format(*first).as_bytes();
            let length = head.len().saturating_add(rest.len().saturating_mul(9));
            check_timeout_length(self.prefix, length, limit)?;
            writer::reserve(sql, length, limit)?;
            sql.extend_from_slice(head);
            self.rendered = 1;
        }
        let count = (groups.len() - self.rendered).min(TIMEOUT_WORK);
        for group in groups.iter().rev().skip(self.rendered).take(count) {
            let text = buffer.format(*group).as_bytes();
            sql.extend_from_slice(&b"000000000"[text.len()..]);
            sql.extend_from_slice(text);
        }
        self.rendered += count;
        Ok(self.rendered == groups.len())
    }
}

enum TimeoutWriterState {
    Small(NonZeroU128),
    Wide(WideTimeout),
    Finished,
}

/// Private SQL assembly for a single positive timeout assignment. Callers
/// receive the request bytes only once the whole assignment fits.
pub struct TimeoutWriter {
    sql: Vec<u8>,
    limit: usize,
    state: TimeoutWriterState,
}

impl TimeoutWriter {
    /// Start from the SET prefix, excluding the COM_QUERY opcode.
    ///
    /// # Errors
    /// Returns a wire limit or allocation error if wide conversion cannot start.
    pub fn new(sql: Vec<u8>, value: ServerTimeout, limit: usize) -> Result<Self, WireError> {
        let state = match value.0 {
            TimeoutMagnitude::Small(value) => TimeoutWriterState::Small(value),
            TimeoutMagnitude::Large(words) => TimeoutWriterState::Wide(WideTimeout::new(
                words,
                sql.len().saturating_add(1),
                limit,
            )?),
        };
        Ok(Self { sql, limit, state })
    }

    /// Do one bounded batch, returning a control checkpoint or complete SQL.
    ///
    /// # Errors
    /// Returns an exact request limit, conversion or allocation failure.
    pub fn step(&mut self) -> Result<Step<Vec<u8>>, WireError> {
        match &mut self.state {
            TimeoutWriterState::Small(value) => {
                let mut buffer = IntegerBuffer::new();
                let text = buffer.format(value.get()).as_bytes();
                check_timeout_length(self.sql.len().saturating_add(1), text.len(), self.limit)?;
                writer::append(&mut self.sql, text, self.limit)?;
            }
            TimeoutWriterState::Wide(value) => {
                if !value.step(&mut self.sql, self.limit)? {
                    return Ok(Step::Control);
                }
            }
            TimeoutWriterState::Finished => {
                return Err(WireError::Malformed(
                    "server timeout writer already consumed",
                ));
            }
        }
        self.state = TimeoutWriterState::Finished;
        Ok(Step::Ready(std::mem::take(&mut self.sql)))
    }
}

fn check_timeout_length(prefix: usize, digits: usize, limit: usize) -> Result<(), WireError> {
    let required = prefix.saturating_add(digits);
    if required > limit {
        return Err(WireError::Limit { required, limit });
    }
    Ok(())
}

fn integer_error(error: IntegerError) -> WireError {
    match error {
        IntegerError::Allocation(error) => error.into(),
        IntegerError::Representation => WireError::Malformed("invalid server timeout digits"),
    }
}

fn packet_limit(rows: &Buffered, column: usize) -> Result<usize, InitializeError> {
    let limit = number(rows, column)?
        .try_into()
        .map_err(|_| InitializeError::Confirmation("server packet limit"))?;
    if limit == 0 {
        return Err(InitializeError::Confirmation(
            "positive server packet limit",
        ));
    }
    Ok(limit)
}

fn one_row(response: Response, columns: usize) -> Result<Buffered, InitializeError> {
    match response {
        Response::Rows(rows) if rows.row_count == 1 && rows.columns.len() == columns => Ok(rows),
        _ => Err(InitializeError::Confirmation(
            "one complete internal confirmation row",
        )),
    }
}
fn value(rows: &Buffered, column: usize) -> Result<Option<&[u8]>, InitializeError> {
    rows.row(0)
        .and_then(|row| row.get(column))
        .ok_or(InitializeError::Confirmation("confirmation field"))?
        .get(&rows.bytes)
        .map_err(Into::into)
}
fn text(rows: &Buffered, column: usize) -> Result<&str, InitializeError> {
    std::str::from_utf8(
        value(rows, column)?.ok_or(InitializeError::Confirmation("non-NULL session text"))?,
    )
    .map_err(|_| InitializeError::Confirmation("ASCII session variable text"))
}
fn number(rows: &Buffered, column: usize) -> Result<u64, InitializeError> {
    text(rows, column)?
        .parse()
        .map_err(|_| InitializeError::Confirmation("unsigned session number"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{Pool, Scope};
    use crate::result::text::Receiver;
    use mysql_common::constants::{CapabilityFlags, ColumnType};
    use mysql_common::packets::Column;
    use mysql_common::proto::MySerialize;

    fn options() -> Options {
        Options {
            encoding: charset::resolve(None, None).unwrap(),
            autocommit: true,
            sql_mode: None,
            server_timeouts: [None, None, None, None],
            result_memory_limit: 1 << 20,
        }
    }

    #[test]
    fn short_settings_start_sending_in_the_probe_completion_step() {
        use crate::protocol::auth::AuthPath;
        use crate::session::connect::ServerMetadata;
        use crate::session::query::RequestProgress;
        use crate::transport::channel::Channel;
        use crate::transport::deadline::{IoBudget, TimeoutKind};
        use crate::transport::socket::Transport;
        use std::io::Write;
        use std::net::TcpListener;
        use std::time::Duration;

        for small in [false, true] {
            let mut options = options();
            if small {
                options.sql_mode = Some("ANSI".into());
                options.server_timeouts =
                    [1, 2, 3, 4].map(|n| Some(ServerTimeout::new(NonZeroU128::new(n).unwrap())));
            }
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let mut transport = Transport::tcp(listener.local_addr().unwrap()).unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            assert!(transport.connected().unwrap());
            let mut column = Vec::new();
            Column::new(ColumnType::MYSQL_TYPE_LONGLONG).serialize(&mut column);
            // Preload only the probe reply. The peer never answers SET.
            let mut reply = Vec::new();
            for (i, packet) in [
                &[2][..],
                &column,
                &column,
                b"\x0516384\xfb",
                &[0xfe, 0, 0, 2, 0, 0, 0],
            ]
            .into_iter()
            .enumerate()
            {
                reply.extend_from_slice(&[
                    u8::try_from(packet.len()).unwrap(),
                    0,
                    0,
                    (i + 1) as u8,
                ]);
                reply.extend_from_slice(packet);
            }
            peer.write_all(&reply).unwrap();
            let mut job = Initialize {
                establish: None,
                authenticated: Some(Authenticated {
                    channel: Channel::new(transport, false),
                    capabilities: CapabilityFlags::CLIENT_PROTOCOL_41
                        | CapabilityFlags::CLIENT_DEPRECATE_EOF,
                    metadata: ServerMetadata {
                        version: "8.4.0".into(),
                        version_tuple: (8, 4, 0),
                        connection_id: 1,
                        status: StatusFlags::empty(),
                        auth_path: AuthPath::Direct,
                    },
                    budget: IoBudget::new(
                        TimeoutKind::Connect,
                        Some(Duration::from_secs(5)),
                        None,
                        None,
                    ),
                    max_send: 16384,
                    max_receive: 16384,
                }),
                options,
                phase: Phase::Probe,
                query: None,
                settings: None,
                maximum: 0,
                database: None,
            };
            job.prepare_query(b"SELECT @@SESSION.max_allowed_packet,DATABASE()")
                .unwrap();
            while matches!(job.phase, Phase::Probe) {
                assert!(matches!(job.advance().unwrap(), Step::Control));
            }
            assert!(matches!(job.phase, Phase::Apply));
            assert_ne!(
                job.query.as_ref().unwrap().progress(),
                RequestProgress::NotSent
            );
        }
    }

    #[test]
    fn settings_move_the_command_buffer_and_count_the_opcode_once() {
        let mut options = options();
        let mut builder = SettingsBuilder::new(&options, usize::MAX).unwrap();
        let pointer = builder.sql.as_ptr();
        let Step::Ready(request) = builder.step(&mut options, usize::MAX).unwrap() else {
            panic!("unexpected checkpoint");
        };
        assert_eq!(request.as_ptr(), pointer);
        assert!(request.starts_with(b"\x03SET SESSION "));
        let suffix =
            b",net_read_timeout=1,net_write_timeout=2,wait_timeout=3,innodb_lock_wait_timeout=4";
        let required = request.len() + suffix.len();
        for limit in [required - 1, required] {
            options.server_timeouts =
                [1, 2, 3, 4].map(|n| Some(ServerTimeout::new(NonZeroU128::new(n).unwrap())));
            let mut builder = SettingsBuilder::new(&options, limit).unwrap();
            if limit == required {
                assert!(
                    matches!(builder.step(&mut options, limit).unwrap(), Step::Ready(sql) if sql == [request.as_slice(),suffix].concat())
                );
            } else {
                assert!(
                    matches!(builder.step(&mut options, limit), Err(WireError::Limit{required: n, ..}) if n == required)
                );
            }
        }
    }

    #[test]
    fn long_mode_and_wide_timeout_resume_privately_under_exact_limits() {
        let mut options = options();
        let mut expected = settings_prefix(&options, usize::MAX).unwrap();
        let mode = "a".repeat(MODE_WINDOW - 1) + "界";
        expected.extend_from_slice(b",sql_mode=CAST(X'");
        expected.extend_from_slice(&b"61".repeat(MODE_WINDOW - 1));
        expected.extend_from_slice(b"E7958C' AS BINARY)");
        let mode_width = expected.len();
        options.sql_mode = Some(mode.clone());
        assert!(
            matches!(SettingsBuilder::new(&options, mode_width-1), Err(WireError::Limit{required, ..}) if required == mode_width)
        );
        let mut partial = SettingsBuilder::new(&options, mode_width).unwrap();
        assert!(matches!(
            partial.step(&mut options, mode_width).unwrap(),
            Step::Control
        ));
        assert_eq!(partial.mode_offset, MODE_WINDOW);
        drop(partial);

        expected.extend_from_slice(b",wait_timeout=10000000000000000000000000000000000000009");
        for limit in [expected.len() - 1, expected.len()] {
            options.sql_mode = Some(mode.clone());
            options.server_timeouts[2] = Some(
                ServerTimeout::from_words(vec![9, 3119866112, 1554300843, 1663693251, 29]).unwrap(),
            );
            let mut builder = SettingsBuilder::new(&options, limit).unwrap();
            assert!(matches!(
                builder.step(&mut options, limit).unwrap(),
                Step::Control
            ));
            assert!(matches!(
                builder.step(&mut options, limit).unwrap(),
                Step::Control
            ));
            assert!(builder.sql.ends_with(b",wait_timeout="));
            match builder.step(&mut options, limit) {
                Ok(Step::Ready(sql)) if limit == expected.len() => assert_eq!(sql, expected),
                Err(WireError::Limit { required, .. }) if limit < expected.len() => {
                    assert_eq!(required, expected.len())
                }
                _ => panic!("expected complete SET or exact size failure"),
            }
        }
    }

    #[test]
    fn timeout_width_is_checked_before_decimal_conversion() {
        let mut words = vec![0; 31_251];
        words[31_250] = 1;
        assert!(matches!(
            TimeoutWriter::new(b"x=".to_vec(), ServerTimeout::from_words(words).unwrap(), 32),
            Err(WireError::Limit { required, limit: 32 }) if required > 300_000
        ));
        let mut small = TimeoutWriter::new(
            b"x=".to_vec(),
            ServerTimeout::new(NonZeroU128::new(9).unwrap()),
            4,
        )
        .unwrap();
        assert!(matches!(small.step().unwrap(), Step::Ready(sql) if sql == b"x=9"));
    }

    #[test]
    fn wide_timeout_yields_before_publishing_exact_sql_or_a_size_error() {
        let expected = b"x=10000000000000000000000000000000000000009";
        for limit in [expected.len(), expected.len() + 1] {
            let mut writer = TimeoutWriter::new(
                b"x=".to_vec(),
                ServerTimeout::from_words(vec![9, 3119866112, 1554300843, 1663693251, 29]).unwrap(),
                limit,
            )
            .unwrap();
            assert!(matches!(writer.step().unwrap(), Step::Control));
            match writer.step() {
                Ok(Step::Ready(sql)) => {
                    assert_eq!(limit, expected.len() + 1);
                    assert_eq!(sql, expected);
                }
                Err(WireError::Limit { required, .. }) => {
                    assert_eq!(limit, expected.len());
                    assert_eq!(required, expected.len() + 1);
                }
                _ => panic!("expected complete SQL or precise packet-limit error"),
            }
        }
    }

    #[test]
    fn huge_in_packet_timeout_can_be_dropped_after_one_batch() {
        let mut words = vec![0; 31_251];
        words[31_250] = 1;
        let mut writer = TimeoutWriter::new(
            b"x=".to_vec(),
            ServerTimeout::from_words(words).unwrap(),
            1 << 20,
        )
        .unwrap();
        assert!(matches!(writer.step().unwrap(), Step::Control));
        assert_eq!(writer.sql, b"x=");
        let TimeoutWriterState::Wide(wide) = writer.state else {
            panic!("expected resumable wide conversion");
        };
        assert!(wide.conversion.groups().is_none());
    }

    #[test]
    fn zero_packet_limit_is_rejected_from_a_real_confirmation_row() {
        let mut column = Vec::new();
        Column::new(ColumnType::MYSQL_TYPE_LONGLONG).serialize(&mut column);
        for (text, expected) in [(b'0', None), (b'8', Some(8))] {
            let scope = Scope::new(Pool::new(4096), 4096).unwrap();
            let flags = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
            let mut receiver = Receiver::new(flags, scope, false).unwrap();
            for packet in [&[1][..], &column, &[1, text]] {
                assert!(receiver.push(packet).unwrap().is_none());
            }
            let response = receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap().unwrap();
            let rows = one_row(response, 1).unwrap();
            match expected {
                Some(limit) => assert_eq!(packet_limit(&rows, 0).unwrap(), limit),
                None => assert!(matches!(
                    packet_limit(&rows, 0),
                    Err(InitializeError::Confirmation(
                        "positive server packet limit"
                    ))
                )),
            }
        }
    }
}
