//! Confirmed session facts updated only at complete protocol boundaries.

use super::initialize::{Confirmed, TIMEOUT_NAMES, read_timeouts};
use crate::charset::{self, codec::Codec, output::OutputCodec};
use crate::protocol::framing::WireError;
use mysql_common::constants::{SessionStateType, StatusFlags};
use mysql_common::packets::{OkPacket, session_state_change::SessionStateChange};

fn try_owned_bytes(bytes: &[u8]) -> Result<Vec<u8>, WireError> {
    let mut owned = Vec::new();
    owned.try_reserve_exact(bytes.len())?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

/// Copy validated session text with a fallible reservation.
pub(super) fn try_owned_str(text: &str) -> Result<String, WireError> {
    let mut owned = String::new();
    owned.try_reserve_exact(text.len())?;
    owned.push_str(text);
    Ok(owned)
}

/// A completely confirmed native input/metadata context. Commands use current
/// facts; auxiliary calls may independently copy the latest complete reference.
#[derive(Debug, Clone, Copy)]
pub struct ExecutionContext {
    /// Direct input writing policy and actual logical-send bound.
    pub binding: crate::bind::Context,
    /// Actual result-label encoding.
    pub metadata: OutputCodec,
}

/// Which required fact prevents using the current execution context.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum ContextError {
    /// The actual sending charset is unknown or unsupported.
    #[error(
        "The actual client charset is unknown or unsupported; it is not reinterpreted as utf8mb4"
    )]
    ClientCharset,
    /// The lexical SQL mode is not confirmed.
    #[error("SQL mode is not confirmed; safe binding requires a confirmed session context")]
    SqlMode,
    /// The current result metadata encoding is not known or supported.
    #[error("actual result metadata encoding is unknown or unsupported")]
    MetadataCharset,
}

/// One actual, independently known session role. None means unconfirmed;
/// a known NULL character_set_results is represented by Some(None).
#[derive(Debug)]
pub struct Facts {
    // Immutable for the lifetime of this transport, including reconfirmation.
    vector_supported: bool,
    /// Actual COM_QUERY multi-statement permission, confirmed by handshake or
    /// COM_SET_OPTION. SQL text cannot change this protocol option.
    pub multi_statements: Option<bool>,
    /// Latest applicable confirmed status; absence does not mean no transaction.
    pub status: Option<StatusFlags>,
    /// Confirmed schema bytes, known no schema, or unconfirmed.
    pub database: Option<Option<Vec<u8>>>,
    /// Actual time-zone token, never inferred from the client's local zone.
    pub time_zone: Option<String>,
    /// Actual SQL mode, including the meaningful empty mode string.
    pub sql_mode: Option<String>,
    /// Sending role; changing result conversion does not change this field.
    pub client_charset: Option<String>,
    /// Server interpretation role, independent of sending and results.
    pub connection_charset: Option<String>,
    /// Actual result conversion role; Some(None) means no conversion.
    pub results_charset: Option<Option<String>>,
    /// Actual connection collation, without aliasing server utf8 to utf8mb4.
    pub connection_collation: Option<String>,
    /// Actual server timeout values; None denotes invalidated knowledge.
    pub server_timeouts: [Option<u64>; 4],
    /// Server packet limit confirmed at connect, not a requested substitute.
    pub server_packet_limit: usize,
}
impl From<Confirmed> for Facts {
    fn from(value: Confirmed) -> Self {
        let charset = value.encoding.charset.name;
        Self {
            vector_supported: false,
            multi_statements: None,
            status: Some(value.status),
            database: Some(value.database.map(String::into_bytes)),
            time_zone: Some(value.time_zone),
            sql_mode: Some(value.sql_mode),
            client_charset: Some(charset.to_owned()),
            connection_charset: Some(charset.to_owned()),
            results_charset: Some(Some(charset.to_owned())),
            connection_collation: Some(value.encoding.collation.name.to_owned()),
            server_timeouts: value.server_timeouts.map(Some),
            server_packet_limit: value.server_packet_limit,
        }
    }
}
impl Facts {
    pub(super) fn from_handshake(
        value: Confirmed,
        metadata: &super::connect::ServerMetadata,
    ) -> Self {
        Self {
            vector_supported: metadata.version_tuple >= (9, 7, 0),
            ..value.into()
        }
    }

    /// Prepare the same authoritative context for all input/output consumers.
    /// No unknown fact is repaired from an older auxiliary reference.
    ///
    /// # Errors
    /// Identifies the exact required fact that is unavailable.
    pub fn execution_context(&self, send_limit: usize) -> Result<ExecutionContext, ContextError> {
        let codec = self.client_codec().ok_or(ContextError::ClientCharset)?;
        let mode = self.sql_mode.as_ref().ok_or(ContextError::SqlMode)?;
        let contains = |token| mode.split(',').any(|part| part == token);
        Ok(ExecutionContext {
            binding: crate::bind::Context {
                codec,
                vector_supported: self.vector_supported,
                no_backslash_escapes: contains("NO_BACKSLASH_ESCAPES"),
                ansi_quotes: contains("ANSI_QUOTES"),
                utc_confirmed: self.utc_confirmed(),
                limit: send_limit.min(self.server_packet_limit),
            },
            metadata: self.metadata_codec().ok_or(ContextError::MetadataCharset)?,
        })
    }

    /// Apply only a fully received OK/terminator. Unmentioned facts retain their
    /// independently confirmed values; a general change hint invents no value.
    ///
    /// # Errors
    /// Malformed tracking payloads or non-ASCII system identities invalidate
    /// safe reuse at the caller, instead of performing lossy normalization.
    pub fn apply(&mut self, completion: &OkPacket<'_>) -> Result<(), WireError> {
        self.status = Some(completion.status_flags());
        let entries = completion
            .session_state_info()
            .map_err(|_| WireError::Malformed("invalid session tracking envelope"))?;
        for entry in entries {
            // Only these payloads supply facts used by this client. In
            // particular STATE_CHANGE is a raw ASCII hint in real MySQL
            // replies, not the length-encoded value assumed by the dependency's
            // generic decoder; the hint supplies no variable values to apply.
            if !matches!(
                entry.data_type(),
                SessionStateType::SESSION_TRACK_SYSTEM_VARIABLES
                    | SessionStateType::SESSION_TRACK_SCHEMA
            ) {
                continue;
            }
            match entry.decode().map_err(WireError::Decode)? {
                SessionStateChange::SystemVariables(values) => {
                    for value in values {
                        self.variable(value.name_bytes(), value.value_bytes())?;
                    }
                }
                SessionStateChange::Schema(schema) => {
                    self.database = Some(if schema.as_bytes().is_empty() {
                        None
                    } else {
                        Some(try_owned_bytes(schema.as_bytes())?)
                    });
                }
                _ => (),
            }
        }
        Ok(())
    }
    fn variable(&mut self, name: &[u8], value: &[u8]) -> Result<(), WireError> {
        let text = || {
            if !value.is_ascii() {
                return Err(WireError::Malformed("non-ASCII tracked system identity"));
            }
            let text = std::str::from_utf8(value)
                .map_err(|_| WireError::Malformed("invalid tracked system identity"))?;
            try_owned_str(text)
        };
        match name {
            b"time_zone" => self.time_zone = Some(text()?),
            b"sql_mode" => self.sql_mode = Some(text()?),
            b"character_set_client" => self.client_charset = Some(text()?),
            b"character_set_connection" => self.connection_charset = Some(text()?),
            b"character_set_results" => {
                self.results_charset =
                    Some(if value.eq_ignore_ascii_case(b"NULL") || value.is_empty() {
                        None
                    } else {
                        Some(text()?)
                    });
            }
            b"collation_connection" => self.connection_collation = Some(text()?),
            // The protocol status is the authoritative autocommit fact. A
            // textual variable value cannot override its actual status bits.
            b"autocommit" => (),
            name => {
                let Some(index) = TIMEOUT_NAMES
                    .iter()
                    .position(|timeout| timeout.as_bytes() == name)
                else {
                    return Ok(());
                };
                let number = std::str::from_utf8(value)
                    .ok()
                    .filter(|value| {
                        !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or(WireError::Malformed("invalid tracked server timeout"))?;
                self.server_timeouts[index] = Some(number);
            }
        }
        Ok(())
    }
    /// Borrow the precise supported sending codec. Configuration aliases must
    /// preserve the actual server charset identity.
    #[must_use]
    pub fn client_codec(&self) -> Option<Codec> {
        let name = self.client_charset.as_deref()?;
        let resolved = charset::resolve(Some(name), None).ok()?;
        (resolved.charset.name == name).then(|| Codec::new(resolved.charset))
    }
    /// Name metadata follows actual result conversion; without conversion the
    /// supported MySQL lines report system metadata using utf8mb3.
    #[must_use]
    pub fn metadata_codec(&self) -> Option<OutputCodec> {
        match self.results_charset.as_ref()? {
            None => Some(OutputCodec::Utf8mb3),
            // binary disables result transcoding, just like NULL. Metadata and
            // diagnostics retain their system text encoding; this does not
            // change a binary data field's independent bytes output policy.
            Some(name) if name == "binary" => Some(OutputCodec::Utf8mb3),
            Some(name) => charset::by_charset_name(name).map(OutputCodec::for_charset),
        }
    }
    /// Exact UTC policy for automatic aware-datetime conversion. SYSTEM and
    /// zone names currently at offset zero are deliberately not accepted.
    #[must_use]
    pub fn utc_confirmed(&self) -> bool {
        self.time_zone.as_deref() == Some("+00:00")
    }
    /// Mark only transaction/autocommit knowledge unavailable after a complete
    /// ERR whose SQL effects cannot be inferred. It does not retire the wire.
    pub fn invalidate_status(&mut self) {
        self.status = None;
    }
    /// Invalidate dependencies after evidence of a partial settings operation
    /// or broken tracking. This does not rewrite their old values as defaults.
    pub fn invalidate_settings(&mut self) {
        self.time_zone = None;
        self.sql_mode = None;
        self.client_charset = None;
        self.connection_charset = None;
        self.results_charset = None;
        self.connection_collation = None;
        self.server_timeouts = [None; 4];
    }
    /// A request may have changed the session without delivering its final
    /// confirmation. Retiring the socket cannot make older mutable facts true.
    /// Connection identity, the fixed server packet limit and owned results
    /// remain independent of this invalidated knowledge.
    pub fn invalidate_unconfirmed(&mut self) {
        self.invalidate_status();
        self.invalidate_settings();
        self.database = None;
    }
}

impl Facts {
    /// Restore only the execution context after evidence of uncertain settings.
    /// The fixed six-field SELECT is decoded using its own actual metadata,
    /// including server-only result encodings, never the stale session cache.
    ///
    /// # Errors
    /// Rejects missing fields, unknown encodings, non-ASCII system identities
    /// or invalid ownership; no partial settings combination is published.
    pub fn confirm_context(
        &mut self,
        rows: &crate::result::text::Buffered,
    ) -> Result<(), WireError> {
        if rows.row_count != 1 || rows.columns.len() != 6 {
            return Err(WireError::Malformed(
                "execution context confirmation must contain one row of six fields",
            ));
        }
        self.confirm_context_row(rows)
    }
    fn confirm_context_row(
        &mut self,
        rows: &crate::result::text::Buffered,
    ) -> Result<(), WireError> {
        let field = |index| confirmation_ascii(rows, index);
        let client =
            field(0)?.ok_or(WireError::Malformed("client charset confirmation is NULL"))?;
        let connection = field(1)?.ok_or(WireError::Malformed(
            "connection charset confirmation is NULL",
        ))?;
        let results = field(2)?;
        let collation = field(3)?.ok_or(WireError::Malformed(
            "connection collation confirmation is NULL",
        ))?;
        let mode = field(4)?.ok_or(WireError::Malformed("SQL mode confirmation is NULL"))?;
        let zone = field(5)?.ok_or(WireError::Malformed("time zone confirmation is NULL"))?;
        self.client_charset = Some(client);
        self.connection_charset = Some(connection);
        self.results_charset = Some(results);
        self.connection_collation = Some(collation);
        self.sql_mode = Some(mode);
        self.time_zone = Some(zone);
        Ok(())
    }
    /// Confirm arbitrary user initialization from actual values, including
    /// changes made while tracking was temporarily disabled. The caller runs
    /// this bounded confirmation between SQL units and checks tracking at exit.
    ///
    /// # Errors
    /// Rejects malformed native rows without publishing a partial context.
    pub fn confirm_initialization(
        &mut self,
        rows: &crate::result::text::Buffered,
    ) -> Result<bool, WireError> {
        use crate::result::decode::{Integer, integer};
        const TIMEOUT_FIRST: usize = 6;
        const TRACKED_COLUMN: usize = TIMEOUT_FIRST + TIMEOUT_NAMES.len();
        if rows.row_count != 1 || rows.columns.len() != TRACKED_COLUMN + 3 {
            return Err(WireError::Malformed(
                "user initialization confirmation must contain one row of thirteen fields",
            ));
        }
        let raw = |index: usize| {
            rows.row(0)
                .and_then(|fields| fields.get(index))
                .ok_or(WireError::Malformed(
                    "missing initialization confirmation field",
                ))?
                .get(&rows.bytes)
        };
        let number = |index: usize| -> Result<u64, WireError> {
            let data = raw(index)?.ok_or(WireError::Malformed("NULL initialization number"))?;
            match integer(data, true, 64)
                .map_err(|_| WireError::Malformed("invalid initialization number"))?
            {
                Integer::Unsigned(value) => Ok(value),
                _ => Err(WireError::Malformed("signed initialization number")),
            }
        };
        let timeouts = read_timeouts(TIMEOUT_FIRST, number)?;
        let tracked = confirmation_ascii(rows, TRACKED_COLUMN)?
            .ok_or(WireError::Malformed("NULL session tracking configuration"))?;
        let schema = number(TRACKED_COLUMN + 1)?;
        let tracking_ready = schema == 1
            && (tracked.trim() == "*"
                || super::initialize::TRACKED
                    .split(',')
                    .filter(|name| *name != "autocommit")
                    .all(|required| {
                        tracked
                            .split(',')
                            .any(|name| name.trim().eq_ignore_ascii_case(required))
                    }));
        let database = raw(TRACKED_COLUMN + 2)?
            .map(|bytes| -> Result<Vec<u8>, WireError> {
                std::str::from_utf8(bytes)
                    .map_err(|_| WireError::Malformed("invalid UTF-8 database confirmation"))?;
                try_owned_bytes(bytes)
            })
            .transpose()?;
        self.confirm_context_row(rows)?;
        self.server_timeouts = timeouts.map(Some);
        self.database = Some(database);
        Ok(tracking_ready)
    }
    /// Whether a future user command lacks a fact required by its native
    /// input/metadata preparation. Known NULL results are not missing facts.
    #[must_use]
    pub fn needs_context(&self) -> bool {
        self.client_charset.is_none()
            || self.connection_charset.is_none()
            || self.results_charset.is_none()
            || self.connection_collation.is_none()
            || self.sql_mode.is_none()
            || self.time_zone.is_none()
    }
}

fn confirmation_ascii(
    rows: &crate::result::text::Buffered,
    index: usize,
) -> Result<Option<String>, WireError> {
    let Some(data) = rows
        .row(0)
        .and_then(|fields| fields.get(index))
        .ok_or(WireError::Malformed("missing confirmation field"))?
        .get(&rows.bytes)?
    else {
        return Ok(None);
    };
    let column = rows
        .columns
        .get(index)
        .ok_or(WireError::Malformed("missing context confirmation column"))?;
    let codec = OutputCodec::for_collation(column.collation_id);
    let mut value = String::new();
    value
        .try_reserve(data.len())
        .map_err(WireError::Allocation)?;
    let mut position = 0;
    while position < data.len() {
        let (point, end) = codec.point(data, position).map_err(|_| {
            WireError::Malformed(
                "context confirmation uses an unsupported or invalid text encoding",
            )
        })?;
        if !point.is_ascii() {
            return Err(WireError::Malformed("context system identity is not ASCII"));
        }
        value.push(point);
        position = end;
    }
    Ok(Some(value))
}
