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
    standalone: bool,
    change: CheckoutChange,
    baseline: Option<Baseline>,
    tracking_ready: bool,
    login_has_database: bool,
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
            standalone: false,
            change: CheckoutChange::Unknown,
            baseline: None,
            tracking_ready: false,
            login_has_database: value.database.is_some(),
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
        baseline: Option<Baseline>,
    ) -> Self {
        Self {
            tracking_ready: baseline.is_some(),
            change: if baseline.is_some() {
                CheckoutChange::Clean
            } else {
                CheckoutChange::Unknown
            },
            baseline,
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
        let mut charset_changed = false;
        let mut collation_changed = false;
        for entry in entries {
            match entry.data_type() {
                // Every type 2 is evidence, irrespective of its raw ASCII
                // payload. The generic length-encoded decoder cannot read it.
                SessionStateType::SESSION_TRACK_STATE_CHANGE => {
                    self.mark_changed();
                    continue;
                }
                SessionStateType::SESSION_TRACK_SYSTEM_VARIABLES
                | SessionStateType::SESSION_TRACK_SCHEMA => self.mark_changed(),
                _ => continue,
            }
            match entry.decode().map_err(WireError::Decode)? {
                SessionStateChange::SystemVariables(values) => {
                    for value in values {
                        charset_changed |= value.name_bytes() == b"character_set_connection";
                        collation_changed |= value.name_bytes() == b"collation_connection";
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
        // SET NAMES ... COLLATE may report only the charset, even when
        // the name is unchanged. Setting a collation can also change charset.
        // Require a fresh confirmation of the omitted half before binding.
        if charset_changed && !collation_changed {
            self.connection_collation = None;
        }
        if collation_changed && !charset_changed {
            self.connection_charset = None;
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
        self.change = CheckoutChange::Unknown;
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
        self.tracking_ready = false;
        const TIMEOUT_FIRST: usize = 6;
        const TRACKED_COLUMN: usize = TIMEOUT_FIRST + TIMEOUT_NAMES.len();
        if rows.row_count != 1 || rows.columns.len() != TRACKED_COLUMN + 4 {
            return Err(WireError::Malformed(
                "user initialization confirmation must contain one row of fourteen fields",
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
        let tracking_ready = tracking_enabled(&tracked, schema, raw(TRACKED_COLUMN + 3)?);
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
        self.tracking_ready = tracking_ready;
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

pub(super) fn tracking_enabled(tracked: &str, schema: u64, change: Option<&[u8]>) -> bool {
    schema == 1
        && change == Some(b"1")
        && (tracked.trim() == "*"
            || super::initialize::TRACKED.split(',').all(|required| {
                tracked
                    .split(',')
                    .any(|name| name.trim().eq_ignore_ascii_case(required))
            }))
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

/// General change hints since the final delivery confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckoutChange {
    /// No change observed.
    Clean,
    /// A reset is required before reuse.
    Changed,
    /// Insufficient evidence for safe recycling.
    Unknown,
}

/// Proof of a successfully checked initial or post-init delivery.
#[derive(Debug)]
pub struct Baseline {
    autocommit: bool,
    database: Option<Vec<u8>>,
    multi_statements: bool,
}

pub(super) fn validate_delivery(utc: bool, tracking: bool) -> Result<(), &'static str> {
    if !utc {
        return Err("UTC session time zone");
    }
    if !tracking {
        return Err("required session tracking");
    }
    Ok(())
}

impl Baseline {
    pub(super) fn freeze(
        status: StatusFlags,
        database: Option<&[u8]>,
        multi_statements: bool,
    ) -> Result<Self, WireError> {
        Ok(Self {
            autocommit: status.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT),
            database: database.map(try_owned_bytes).transpose()?,
            multi_statements,
        })
    }
}

/// Cleanup required before the next checkout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnPlan {
    /// No transport work.
    ReuseClean,
    /// Only a transaction remains.
    Rollback,
    /// Replay full setup after reset.
    Reset,
    /// Destroy locally.
    Discard,
}

impl Facts {
    /// Call only after completing initialization for standalone delivery.
    /// Permanently disable pool return observation and forbid reuse through
    /// [`SessionSetup::reset`](super::initialize::SessionSetup::reset).
    pub fn mark_standalone(&mut self) {
        self.standalone = true;
    }

    pub(crate) fn is_standalone(&self) -> bool {
        self.standalone
    }

    pub(super) fn needs_observation(&self) -> bool {
        !self.standalone && (self.tracking_ready || self.change == CheckoutChange::Clean)
    }

    pub(super) fn mark_changed(&mut self) {
        self.tracking_ready = false;
        if self.change != CheckoutChange::Unknown {
            self.change = CheckoutChange::Changed;
        }
    }

    /// Classify one window of COM_QUERY or COM_STMT_PREPARE using the live
    /// context. Missing context cannot certify clean SQL.
    pub(crate) fn mutates_session(
        &self,
        request: &mut Vec<u8>,
        scan: &mut crate::bind::template::Observation,
    ) -> Option<bool> {
        self.execution_context(self.server_packet_limit)
            .map_or(Some(true), |ctx| scan.advance(request, &ctx.binding))
    }

    /// RESET preserves the selected schema. A missing login database requires
    /// positive proof of NULL independently of what init SQL selected.
    pub(super) fn can_reset_without_database(&self) -> bool {
        !self.login_has_database && self.tracking_ready && self.database == Some(None)
    }

    /// Record the actual final state after all initialization and option work.
    /// # Errors
    /// Incomplete confirmation or allocation failure prevents publication.
    pub fn confirm_delivery(&mut self) -> Result<(), WireError> {
        let missing = || WireError::Malformed("incomplete pool delivery facts");
        if self.needs_context() || self.server_timeouts.contains(&None) {
            return Err(missing());
        }
        validate_delivery(self.utc_confirmed(), self.tracking_ready)
            .map_err(WireError::Malformed)?;
        self.baseline = Some(Baseline::freeze(
            self.status.ok_or_else(missing)?,
            self.database.as_ref().ok_or_else(missing)?.as_deref(),
            self.multi_statements.ok_or_else(missing)?,
        )?);
        self.change = CheckoutChange::Clean;
        Ok(())
    }

    /// Whether setup has frozen a delivery baseline for this physical session.
    #[must_use]
    pub fn has_delivery_baseline(&self) -> bool {
        self.baseline.is_some()
    }

    /// Last observed change classification.
    #[must_use]
    pub fn checkout_change(&self) -> CheckoutChange {
        self.change
    }

    /// Evaluate after sealing the checkout and before any cleanup command.
    #[must_use]
    pub fn return_plan(
        &self,
        scheduled: bool,
        unread: bool,
        synchronized: bool,
        pool_open: bool,
    ) -> ReturnPlan {
        let (Some(base), Some(status), Some(database), Some(multi)) = (
            &self.baseline,
            self.status,
            &self.database,
            self.multi_statements,
        ) else {
            return ReturnPlan::Discard;
        };
        if self.standalone
            || scheduled
            || unread
            || !synchronized
            || !pool_open
            || self.change == CheckoutChange::Unknown
            || self.needs_context()
            || self.server_timeouts.contains(&None)
            || (base.database.is_none() && database.is_some())
        {
            return ReturnPlan::Discard;
        }
        if self.change == CheckoutChange::Changed
            || !self.tracking_ready
            || !self.utc_confirmed()
            || base.database != *database
            || base.multi_statements != multi
            || base.autocommit != status.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT)
        {
            if !self.login_has_database && !self.can_reset_without_database() {
                return ReturnPlan::Discard;
            }
            return ReturnPlan::Reset;
        }
        if status.contains(StatusFlags::SERVER_STATUS_IN_TRANS) {
            return ReturnPlan::Rollback;
        }
        ReturnPlan::ReuseClean
    }

    /// Copy only closed diagnostic facts. Delivery authority stays with the wire.
    pub(super) fn snapshot(&self) -> Result<Self, WireError> {
        let copy = |value: &Option<String>| value.as_deref().map(try_owned_str).transpose();
        Ok(Self {
            standalone: self.standalone,
            change: CheckoutChange::Unknown,
            baseline: None,
            tracking_ready: false,
            login_has_database: self.login_has_database,
            vector_supported: self.vector_supported,
            multi_statements: self.multi_statements,
            status: self.status,
            database: self
                .database
                .as_ref()
                .map(|db| db.as_deref().map(try_owned_bytes).transpose())
                .transpose()?,
            time_zone: copy(&self.time_zone)?,
            sql_mode: copy(&self.sql_mode)?,
            client_charset: copy(&self.client_charset)?,
            connection_charset: copy(&self.connection_charset)?,
            results_charset: self.results_charset.as_ref().map(copy).transpose()?,
            connection_collation: copy(&self.connection_collation)?,
            server_timeouts: self.server_timeouts,
            server_packet_limit: self.server_packet_limit,
        })
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;
    use crate::memory::{Pool, Scope};
    use crate::result::text::{Buffered, Receiver, Response};
    use crate::session::initialize::TRACKED;
    use mysql_common::constants::{CapabilityFlags, ColumnType};

    fn receiver() -> Receiver {
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41
                | CapabilityFlags::CLIENT_SESSION_TRACK
                | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            scope,
            false,
        )
        .unwrap()
    }
    fn confirmation(tracked: &str, schema: &str, change: &str) -> Buffered {
        let mut receiver = receiver();
        receiver.push(&[14]).unwrap();
        let mut row = Vec::new();
        for (index, value) in [
            "utf8mb4",
            "utf8mb4",
            "utf8mb4",
            "utf8mb4_0900_ai_ci",
            "ANSI_QUOTES",
            "+00:00",
            "11",
            "12",
            "13",
            "14",
            tracked,
            schema,
            "after_init",
            change,
        ]
        .into_iter()
        .enumerate()
        {
            let kind = if matches!(index, 6..=9 | 11 | 13) {
                ColumnType::MYSQL_TYPE_LONGLONG
            } else {
                ColumnType::MYSQL_TYPE_VAR_STRING
            };
            // ColumnDefinition41 puts the collation before the display width.
            let column = [
                3, b'd', b'e', b'f', 0, 0, 0, 0, 0, 12, 45, 0, 255, 0, 0, 0, kind as u8, 0, 0, 0,
                0, 0,
            ];
            receiver.push(&column).unwrap();
            row.push(u8::try_from(value.len()).unwrap());
            row.extend_from_slice(value.as_bytes());
        }
        receiver.push(&row).unwrap();
        let Response::Rows(rows) = receiver
            .push(&[0xfe, 0, 0, 2, 0, 0, 0, 0])
            .unwrap()
            .unwrap()
        else {
            panic!()
        };
        rows
    }
    fn facts() -> Facts {
        let mut facts = Facts::from(Confirmed {
            status: StatusFlags::SERVER_STATUS_AUTOCOMMIT,
            database: Some("login".into()),
            time_zone: String::new(),
            sql_mode: String::new(),
            encoding: charset::resolve(None, None).unwrap(),
            server_timeouts: [1; 4],
            server_packet_limit: 4096,
        });
        facts.multi_statements = Some(false);
        assert!(
            facts
                .confirm_initialization(&confirmation(TRACKED, "1", "1"))
                .unwrap()
        );
        facts.confirm_delivery().unwrap();
        facts
    }
    fn apply(facts: &mut Facts, status: u8, kind: u8, data: &[u8]) {
        let mut ok = vec![
            0,
            0,
            0,
            status,
            0x40,
            0,
            0,
            0,
            (data.len() + 2) as u8,
            kind,
            data.len() as u8,
        ];
        ok.extend_from_slice(data);
        let response = receiver().push(&ok).unwrap().unwrap();
        facts.apply(response.completion()).unwrap()
    }
    fn plan(facts: &Facts) -> ReturnPlan {
        facts.return_plan(false, false, true, true)
    }
    #[test]
    fn full_tracking_and_actual_post_init_baseline_are_required() {
        let mut f = facts();
        assert_eq!(plan(&f), ReturnPlan::ReuseClean);
        for (tracked, schema, change) in [
            (TRACKED, "1", "0"),
            (TRACKED, "0", "1"),
            ("sql_mode", "1", "1"),
            (
                TRACKED.trim_end_matches(",session_track_state_change"),
                "1",
                "1",
            ),
        ] {
            assert!(
                !f.confirm_initialization(&confirmation(tracked, schema, change))
                    .unwrap()
            );
            assert!(f.confirm_delivery().is_err());
        }
        assert!(
            f.confirm_initialization(&confirmation("*", "1", "1"))
                .unwrap()
        );
        f.status = Some(StatusFlags::empty());
        f.multi_statements = Some(true);
        f.confirm_delivery().unwrap();
        assert_eq!(plan(&f), ReturnPlan::ReuseClean);
        f.multi_statements = Some(false);
        assert_eq!(plan(&f), ReturnPlan::Reset);
        f.multi_statements = Some(true);
        f.database = Some(None);
        assert_eq!(plan(&f), ReturnPlan::Reset);
        f.confirm_delivery().unwrap();
        f.database = Some(Some(b"other".to_vec()));
        assert_eq!(plan(&f), ReturnPlan::Discard);
        f.database = None;
        assert_eq!(plan(&f), ReturnPlan::Discard);
    }
    #[test]
    fn standalone_skips_only_pool_observation() {
        let mut f = facts();
        assert!(f.needs_observation());
        assert_eq!(plan(&f), ReturnPlan::ReuseClean);
        apply(&mut f, 3, 5, b"\x08T_______");
        assert_eq!(plan(&f), ReturnPlan::Rollback);
        f.multi_statements = Some(!f.multi_statements.unwrap());
        assert_eq!(plan(&f), ReturnPlan::Reset);
        f.confirm_delivery().unwrap();

        assert!(!f.is_standalone());
        assert!(f.needs_observation());
        assert_eq!(plan(&f), ReturnPlan::Rollback);
        f.mark_standalone();
        let snapshot = f.snapshot().unwrap();
        assert!(snapshot.is_standalone());
        assert!(!snapshot.needs_observation());
        assert_eq!(plan(&snapshot), ReturnPlan::Discard);

        f.confirm_delivery().unwrap();
        assert!(f.is_standalone());
        assert!(!f.needs_observation());
        assert_eq!(plan(&f), ReturnPlan::Discard);
        assert_eq!(f.checkout_change(), CheckoutChange::Clean);
        assert!(f.tracking_ready);
        assert!(f.has_delivery_baseline());
        f.invalidate_status();
        assert_eq!(f.status, None);
        apply(&mut f, 2, 1, b"\x05other");
        assert_eq!(f.status, Some(StatusFlags::from_bits_retain(0x4002)));
        assert_eq!(f.database.as_ref().unwrap().as_deref(), Some(&b"other"[..]));
        assert!(!f.needs_observation());
        assert_eq!(plan(&f), ReturnPlan::Discard);
    }

    #[test]
    fn transaction_flags_do_not_imply_type_two_and_off_cannot_hide() {
        let mut f = facts();
        apply(&mut f, 3, 5, b"\x08T_______");
        assert_eq!(plan(&f), ReturnPlan::Rollback);
        apply(&mut f, 2, 5, b"\x08________");
        assert_eq!(plan(&f), ReturnPlan::ReuseClean);
        apply(&mut f, 2, 2, b"1");
        assert_eq!(f.checkout_change(), CheckoutChange::Changed);
        assert_eq!(plan(&f), ReturnPlan::Reset);
        assert!(f.confirm_delivery().is_err());
        let mut f = facts();
        apply(&mut f, 2, 0, b"\x1asession_track_state_change\x03OFF");
        assert_eq!(plan(&f), ReturnPlan::Reset);
        assert!(f.confirm_delivery().is_err());
        for flags in [
            (true, false, true, true),
            (false, true, true, true),
            (false, false, false, true),
            (false, false, true, false),
        ] {
            assert_eq!(
                facts().return_plan(flags.0, flags.1, flags.2, flags.3),
                ReturnPlan::Discard
            )
        }
    }

    #[test]
    fn all_tracking_evidence_is_sticky_until_verified_delivery() {
        for (kind, payload) in [
            (0, &b"\x1asession_track_state_change\x02ON"[..]),
            (0, b"\x09time_zone\x06+00:00"),
            (1, b"\x0aafter_init"),
            (2, b"0"),
            (2, b"1"),
        ] {
            let mut f = facts();
            apply(&mut f, 2, kind, payload);
            assert_eq!(plan(&f), ReturnPlan::Reset);
            assert!(
                f.confirm_initialization(&confirmation("*", "1", "1"))
                    .unwrap()
            );
            assert_eq!(plan(&f), ReturnPlan::Reset);
            f.time_zone = Some("+03:00".into());
            assert!(f.confirm_delivery().is_err());
            assert_eq!(plan(&f), ReturnPlan::Reset);
        }
    }

    fn observe(f: &Facts, sql: &[u8]) -> bool {
        let mut request = [&[3], sql].concat();
        let mut scan = crate::bind::template::Observation::default();
        loop {
            if let Some(dirty) = f.mutates_session(&mut request, &mut scan) {
                assert_eq!(&request[1..], sql);
                return dirty;
            }
        }
    }

    #[test]
    fn version_comment_boundaries_are_conservative_across_windows() {
        let mut f = facts();
        for mode in ["", "ANSI_QUOTES", "NO_BACKSLASH_ESCAPES"] {
            f.sql_mode = Some(mode.into());
            for sql in [
                "/*!",
                "/*!50000 SELECT",
                "/*! SELECT 'unfinished",
                "/*! SELECT 1 # unfinished",
                "/*! SELECT /* unfinished",
                "/*!99999 SELECT 'unclosed */ SET @x=1",
                "/*!99999 SELECT /* note */ 1 */ CALL p()",
                "/*!99999 SELECT 1 */ /*!99999 SELECT /*+ BKA(t) */ 1 */ SET x=1",
                "/*! SELECT /*! SELECT 1 */ 1 */",
                "/*! SELECT '*/' */",
                "/*! SELECT \"*/\" */",
                "/*! SELECT `*/` */",
                "/*! SELECT '/*' */",
                r"/*! SELECT '\/*' */",
                r"/*! SELECT '\*/' */",
                "/*! SELECT 42 -- */ 'comment\n INTO @test */",
                "/*! SELECT 42 # */ 'comment\n INTO @test */",
                "/*! SELECT 42 # /*\n */",
                "/*! SELECT '*/' AS x */; CALL p()",
            ] {
                assert!(observe(&f, sql.as_bytes()), "{mode}: {sql}");
            }
            for sql in [
                "/* note */ SELECT 1",
                "/*+ MAX_EXECUTION_TIME(1000) */ SELECT 1",
                "SELECT /*+ MAX_EXECUTION_TIME(1000) */ 1",
                "/*!50000 SELECT 'ok' */ SELECT 1",
                "/*!50000 SELECT 'ok' -- comment\n */ SELECT 1",
                "/*!99999 SELECT 1 */ /*!99999 SELECT 2 */ SELECT 1",
            ] {
                assert!(!observe(&f, sql.as_bytes()), "{mode}: {sql}");
            }
        }
        f.sql_mode = Some(String::new());
        // The observation window starts after the command byte.
        const WINDOW: usize = 256 * 1024;
        for (prefix, marker, suffix, dirty) in [
            ("", "/*!", "99999 SELECT 1 */ CALL p()", true),
            ("/*!99999 SELECT ", "/*+", " BKA(t) */ 1 */", true),
            ("/*!99999 SELECT ", "/*", " note */ 1 */", true),
            ("/*! SELECT '", "*/", "' */", true),
            ("/*! SELECT '", r"\*/", "' */", true),
            ("/*! SELECT '", r"\/*", "' */", true),
            ("/*! SELECT 1 ", "-- ", "*/ 'comment\n */", true),
            ("/*! SELECT 1 ", "-- ", "comment\n */ SELECT 1", false),
            ("/*! SELECT 1 ", "*/", " SELECT 1", false),
        ] {
            for cut in 0..=marker.len() {
                let padding = " ".repeat(WINDOW - prefix.len() - cut);
                let sql = format!("{padding}{prefix}{marker}{suffix}");
                assert_eq!(observe(&f, sql.as_bytes()), dirty, "{marker} at {cut}");
            }
        }
    }

    #[test]
    fn sql_observation_shares_quotes_comments_and_encoded_boundaries() {
        let mut f = facts();
        for command in [
            "SET",
            "call",
            "Execute",
            "PREPARE",
            "deallocate",
            "UsE",
            "LOCK",
            "UNLOCK",
            "do",
            "handler",
        ] {
            assert!(observe(
                &f,
                format!("SELECT 1; /* ignore */ {command} x").as_bytes()
            ));
            assert!(observe(&f, format!("/*!80000 {command} x */").as_bytes()));
        }
        for sql in [
            "SELECT 'a@b', @@version",
            "/*!99999 SELECT 1 */ SELECT @@version",
            "/* SET x */ INSERT INTO t VALUES ('CALL p()')",
            "UPDATE /*+ SET_VAR(sort_buffer_size=32768) */ t SET x=1",
            "UPDATE /*!80000 LOW_PRIORITY */ t SET x=1",
            "DELETE /*+ BKA(t) */ FROM t",
            "UPDATE t SET x='a''@b'",
            "SELECT `@x`, \"@name\"",
            "SELECT 1 /* @x := */ -- @x\n # @x",
            "START TRANSACTION; ROLLBACK",
            "DELETE FROM t WHERE x=';SET @x=2'",
        ] {
            assert!(!observe(&f, sql.as_bytes()), "{sql}");
        }
        for sql in [
            "/*!99999 SELECT 1 */ SET SESSION session_track_state_change=OFF",
            "/*!99999 SELECT 1 */ CALL p()",
            "/*!99999 SELECT 1 */ /*!99999 SELECT 2 */ CALL p()",
            "SELECT 1; /*!99999 SELECT 2 */ SET SESSION time_zone='+00:00'",
            "/*!80000 CALL p()*/ SELECT 1",
            "SELECT 1 INTO @x",
            "SELECT x:=1",
            "SELECT /*!80000 @x */",
            "SELECT 1; -- x\nCALL p()",
        ] {
            assert!(observe(&f, sql.as_bytes()));
        }
        let conditional = format!("/*!99999 SELECT {} */ CALL p()", "1".repeat(300_000));
        assert!(observe(&f, conditional.as_bytes()));
        let mut long = vec![b'x'; 300_000];
        long.splice(..1, b"SELECT '".iter().copied());
        long.extend_from_slice(b"@ignored'; CALL p()");
        assert!(observe(&f, &long));
        f.sql_mode = Some("NO_BACKSLASH_ESCAPES".into());
        assert!(observe(&f, br"SELECT '\', @x"));
        f.sql_mode = Some(String::new());
        assert!(!observe(&f, br"SELECT '\', @x'"));
        f.client_charset = Some("gbk".into());
        assert!(!observe(&f, b"SELECT \x81\x40"));
        assert!(observe(&f, b"SELECT '\x81\x5c', @x"));
    }
}
