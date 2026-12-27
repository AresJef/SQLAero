//! Incremental MySQL URI parsing. Delimiters are recognized before decoding.

#![deny(unsafe_code)]

use super::connect::{
    ClientTimeouts, ConnectConfig, ConnectInputs, PacketAndMemoryLimits, validate_host,
};
use super::size::parse_size;
use crate::session::{
    connect::Endpoint,
    initialize::{self, ServerTimeout, SettingsError, TIMEOUT_NAMES},
};
use crate::transport::{
    compression,
    socket::DEFAULT_TCP_KEEPALIVE_SECS,
    tls::{CaMode, Mode, TlsEndpointError, TlsPolicy, Version},
};
use crate::{charset, protocol::framing::WireError, result::decode};
use std::{
    collections::TryReserveError,
    convert::Infallible,
    fmt, mem,
    net::Ipv6Addr,
    num::NonZeroU128,
    sync::Arc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// Parse failures never format input or the caller's cancellation payload.
#[derive(thiserror::Error)]
pub enum UrlError<E = Infallible> {
    /// Invalid syntax or option.
    #[error("{0}")]
    Invalid(&'static str),
    /// Initialization packet limit or representation failure.
    #[error("{0}")]
    Wire(#[from] WireError),
    /// Insufficient space for a component.
    #[error("URL allocation failed")]
    Allocation(#[from] TryReserveError),
    /// Incompatible TLS target.
    #[error("{0}")]
    Tls(#[from] TlsEndpointError),
    /// Unmodified cancellation token.
    #[error("URL parsing interrupted")]
    Interrupted(E),
}

impl<E> fmt::Debug for UrlError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

use UrlError::Invalid;
const BATCH: usize = 4096;
const SCHEME: &[u8] = b"mysql://";
const MIB: usize = 1 << 20;
const KEYS: [&str; 32] = [
    "unix_socket",
    "ssl_mode",
    "compression",
    "multi_statements",
    "local_infile",
    "charset",
    "collation",
    "autocommit",
    "sql_mode",
    "connect_timeout",
    "read_timeout",
    "write_timeout",
    "operation_timeout",
    "tcp_keepalive",
    TIMEOUT_NAMES[0],
    TIMEOUT_NAMES[1],
    TIMEOUT_NAMES[2],
    TIMEOUT_NAMES[3],
    "decode_json",
    "decode_geometry",
    "decode_vector",
    "decode_set",
    "decode_bit",
    "use_decimal",
    "use_timedelta",
    "decode_text_strict",
    "decode_date_strict",
    "max_allowed_packet",
    "max_received_packet",
    "result_memory_limit",
    "total_result_memory_limit",
    "statement_cache_size",
];

/// Parse without cancellation. An explicit ssl_mode is recorded by
/// `config.inputs().tls_policy.mode().is_some()`. No trust store is loaded.
///
/// # Errors
/// Returns a redacted syntax, allocation, packet or endpoint error.
pub fn parse_url(url: &str) -> Result<ConnectConfig, UrlError> {
    parse_url_checked([url], || Ok(()))
}

/// Parse byte fragments, including splits within UTF-8 and percent escapes.
/// For borrowed scratch buffers use [UrlParser] directly.
///
/// # Errors
/// Returns the same errors as [parse_url] or the original check failure.
pub fn parse_url_checked<E>(
    chunks: impl IntoIterator<Item = impl AsRef<[u8]>>,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<ConnectConfig, UrlError<E>> {
    let mut parser = UrlParser::new();
    for chunk in chunks {
        parser.push(chunk.as_ref(), &mut check)?;
    }
    parser.finish(check)
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Scheme,
    User,
    Password,
    Host,
    Ipv6,
    AfterBracket,
    Port,
    Database,
    Key,
    Value,
    Timeout(usize),
}

#[derive(Default)]
struct Decimal {
    prefix: u128,
    digits: usize,
    tail: Vec<u8>,
}

impl Decimal {
    fn push<E>(&mut self, b: u8) -> Result<(), UrlError<E>> {
        if !b.is_ascii_digit() {
            return Err(Invalid("invalid server timeout"));
        }
        if self.digits == 0 && b == b'0' {
            return Ok(());
        }
        self.digits += 1;
        if self.tail.is_empty()
            && let Some(n) = self
                .prefix
                .checked_mul(10)
                .and_then(|x| x.checked_add(u128::from(b - b'0')))
        {
            self.prefix = n;
        } else {
            self.tail.try_reserve(1)?;
            self.tail.push(b - b'0');
        }
        Ok(())
    }

    // Keep the native prefix inline. Only convert overflow digits after the
    // last query option has fixed the packet budget.
    fn convert<E>(
        &self,
        limit: usize,
        check: &mut impl FnMut() -> Result<(), E>,
    ) -> Result<Option<ServerTimeout>, UrlError<E>> {
        let Some(value) = NonZeroU128::new(self.prefix) else {
            return Ok(None);
        };
        if self.digits > limit {
            return Err(WireError::Limit {
                required: self.digits,
                limit,
            }
            .into());
        }
        if self.tail.is_empty() {
            return Ok(Some(ServerTimeout::new(value)));
        }
        let mut words = Vec::new();
        words.try_reserve_exact(4 + self.tail.len().div_ceil(9))?;
        let mut prefix = self.prefix;
        while prefix != 0 {
            words.push(prefix as u32);
            prefix >>= 32;
        }
        for group in self.tail.chunks(9) {
            let factor = 10_u64.pow(group.len() as u32);
            let mut carry = group
                .iter()
                .fold(0_u64, |n, &digit| n * 10 + u64::from(digit));
            for batch in words.chunks_mut(BATCH) {
                check().map_err(UrlError::Interrupted)?;
                for word in batch {
                    let product = u64::from(*word) * factor + carry;
                    *word = product as u32;
                    carry = product >> 32;
                }
            }
            if carry != 0 {
                words.push(carry as u32);
            }
        }
        Ok(Some(ServerTimeout::from_words(words)?))
    }
}

/// Single-use parser. Drop after any error. No fragment is retained.
pub struct UrlParser {
    part: Part,
    scanned: usize,
    escape: Option<u8>,
    field: Vec<u8>,
    password: Zeroizing<Vec<u8>>,
    user: String,
    host: String,
    port: Option<u16>,
    database: Option<String>,
    seen: u64,
    keepalive: Option<u16>,
    key: &'static str,
    socket: Option<String>,
    mode: Option<Mode>,
    compression: Option<compression::Options>,
    charset: Option<String>,
    collation: Option<String>,
    sql_mode: Option<String>,
    multi: bool,
    local: bool,
    autocommit: bool,
    decode: decode::Options,
    timeouts: ClientTimeouts,
    server: [Decimal; 4],
    limits: PacketAndMemoryLimits,
}

impl UrlParser {
    /// Start a new URI with connection defaults.
    #[must_use]
    pub fn new() -> Self {
        Self {
            multi: true,
            autocommit: true,
            timeouts: ClientTimeouts {
                connect: Some(Duration::from_secs(10)),
                ..Default::default()
            },
            limits: PacketAndMemoryLimits {
                max_allowed_packet: 64 * MIB,
                max_received_packet: 64 * MIB,
                result_memory_limit: 256 * MIB,
                total_result_memory_limit: 512 * MIB,
                statement_cache_size: PacketAndMemoryLimits::DEFAULT_STATEMENT_CACHE_SIZE,
            },
            part: Part::Scheme,
            scanned: 0,
            escape: None,
            field: Vec::new(),
            password: Zeroizing::default(),
            user: String::new(),
            host: String::new(),
            port: None,
            database: None,
            seen: 0,
            keepalive: None,
            key: "",
            socket: None,
            mode: None,
            compression: None,
            charset: None,
            collation: None,
            sql_mode: None,
            local: false,
            decode: decode::Options::default(),
            server: Default::default(),
        }
    }

    /// Consume bytes synchronously. Checkpoints span fragment boundaries.
    ///
    /// # Errors
    /// Returns invalid input, allocation failure or the caller's interruption.
    pub fn push<E>(
        &mut self,
        bytes: &[u8],
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<(), UrlError<E>> {
        for &b in bytes {
            if self.scanned.is_multiple_of(BATCH) {
                check().map_err(UrlError::Interrupted)?;
            }
            if self.part == Part::Scheme {
                if !SCHEME[self.scanned].eq_ignore_ascii_case(&b) {
                    return Err(Invalid("expected mysql://"));
                }
                self.scanned += 1;
                if self.scanned == SCHEME.len() {
                    self.part = Part::User;
                }
                continue;
            }
            self.scanned = self.scanned.wrapping_add(1);
            // Accept raw UTF-8, but ASCII outside the URI repertoire needs escaping.
            if b.is_ascii_control()
                || matches!(
                    b,
                    b' ' | b'#' | b'"' | b'<' | b'>' | b'\\' | b'^' | b'`' | b'{' | b'|' | b'}'
                )
            {
                return Err(Invalid("forbidden URL character"));
            }
            if let Some(high) = self.escape.take() {
                let digit = (b as char)
                    .to_digit(16)
                    .ok_or(Invalid("invalid percent escape"))? as u8;
                // 16 denotes a percent sign with neither nibble read yet.
                if high == 16 {
                    self.escape = Some(digit);
                } else {
                    self.decoded(high * 16 + digit)?;
                }
            } else if b == b'%'
                && !matches!(self.part, Part::Ipv6 | Part::AfterBracket | Part::Port)
            {
                self.escape = Some(16);
            } else {
                self.raw(b)?;
            }
        }
        Ok(())
    }

    fn decoded<E>(&mut self, b: u8) -> Result<(), UrlError<E>> {
        if b == 0 {
            return Err(Invalid("NUL in URL component"));
        }
        match self.part {
            Part::Password => {
                if self.password.len() == self.password.capacity() {
                    // Never realloc a live credential: wipe the old allocation on swap.
                    let mut next = Zeroizing::new(Vec::new());
                    next.try_reserve_exact(self.password.len().saturating_mul(2).max(64))?;
                    next.extend_from_slice(&self.password);
                    self.password = next;
                }
                self.password.push(b);
            }
            Part::Timeout(i) => self.server[i].push(b)?,
            _ => {
                self.field.try_reserve(1)?;
                self.field.push(b);
            }
        }
        Ok(())
    }

    fn text<E>(&mut self) -> Result<String, UrlError<E>> {
        String::from_utf8(mem::take(&mut self.field)).map_err(|_| Invalid("invalid UTF-8"))
    }

    fn raw<E>(&mut self, b: u8) -> Result<(), UrlError<E>> {
        use Part::*;
        match (self.part, b) {
            (User, b':' | b'@') => {
                self.user = self.text()?;
                if self.user.is_empty() {
                    return Err(Invalid("missing user"));
                }
                self.part = if b == b':' { Password } else { Host };
            }
            (Password, b'@') => {
                if self.password.is_empty() || str::from_utf8(&self.password).is_err() {
                    return Err(Invalid("invalid password"));
                }
                self.part = Host;
            }
            (User | Password, b'/' | b'?') | (Host | Port, b'@') => {
                return Err(Invalid("invalid authority"));
            }
            (Host, b'[') if self.field.is_empty() => self.part = Ipv6,
            (Ipv6, b']') => {
                self.host = self.text()?;
                self.host
                    .parse::<Ipv6Addr>()
                    .map_err(|_| Invalid("invalid IPv6 address"))?;
                self.part = AfterBracket;
            }
            (Ipv6, b'%') | (_, b'[' | b']') => return Err(Invalid("invalid host")),
            (Host | AfterBracket, b':') => {
                self.end_endpoint()?;
                self.part = Port;
            }
            (Host | AfterBracket | Port, b'/' | b'?') => {
                self.end_endpoint()?;
                self.part = if b == b'/' { Database } else { Key };
            }
            (AfterBracket, _) => return Err(Invalid("invalid IPv6 suffix")),
            (Port, _) if !b.is_ascii_digit() => return Err(Invalid("invalid port")),
            (Database, b'/') => return Err(Invalid("multiple database segments")),
            (Database, b'?') => {
                self.end_database()?;
                self.part = Key;
            }
            (Key, b'&') => return Err(Invalid("missing query value")),
            (Key, b'=') => {
                let index = KEYS
                    .iter()
                    .position(|key| key.as_bytes() == self.field)
                    .ok_or(Invalid("unknown query key"))?;
                if self.seen & (1 << index) != 0 {
                    return Err(Invalid("duplicate query key"));
                }
                self.seen |= 1 << index;
                self.key = KEYS[index];
                self.field.clear();
                self.part = TIMEOUT_NAMES
                    .iter()
                    .position(|&k| k == self.key)
                    .map_or(Value, Timeout);
            }
            (Value | Timeout(_), b'&') => {
                self.end_value()?;
                self.part = Key;
            }
            _ => self.decoded(b)?,
        }
        Ok(())
    }

    fn end_endpoint<E>(&mut self) -> Result<(), UrlError<E>> {
        if self.part == Part::Host {
            self.host = self.text()?;
            if self.host.contains(':') {
                return Err(Invalid("IPv6 requires brackets"));
            }
            if !self.host.is_empty() {
                validate_host(&self.host).map_err(|_| Invalid("invalid host"))?;
            }
        } else if self.part == Part::Port {
            let port = self
                .text()?
                .parse::<u16>()
                .map_err(|_| Invalid("invalid port"))?;
            if port == 0 {
                return Err(Invalid("invalid port"));
            }
            self.port = Some(port);
        }
        Ok(())
    }

    fn end_database<E>(&mut self) -> Result<(), UrlError<E>> {
        if !self.field.is_empty() {
            self.database = Some(self.text()?);
        }
        Ok(())
    }

    fn end_value<E>(&mut self) -> Result<(), UrlError<E>> {
        if let Part::Timeout(i) = self.part {
            if self.server[i].digits == 0 {
                return Err(Invalid("expected a positive server timeout"));
            }
            return Ok(());
        }
        let value = self.text()?;
        if value.is_empty() && self.key != "sql_mode" {
            return Err(Invalid("empty query value"));
        }
        let boolean = || {
            if value.eq_ignore_ascii_case("true") {
                Ok(true)
            } else if value.eq_ignore_ascii_case("false") {
                Ok(false)
            } else {
                Err(Invalid("expected true or false"))
            }
        };
        let size = || parse_size(&value).map_err(|_| Invalid("invalid size"));
        match self.key {
            "statement_cache_size" if value.bytes().all(|b| b.is_ascii_digit()) => {
                self.limits.statement_cache_size = value
                    .parse()
                    .map_err(|_| Invalid("invalid statement_cache_size"))?;
                if self.limits.statement_cache_size
                    > PacketAndMemoryLimits::MAX_STATEMENT_CACHE_SIZE
                {
                    return Err(Invalid("invalid statement_cache_size"));
                }
            }
            "statement_cache_size" => return Err(Invalid("invalid statement_cache_size")),
            "unix_socket" => self.socket = Some(value),
            "ssl_mode" => {
                if value.trim() != value {
                    return Err(Invalid("invalid TLS mode"));
                }
                self.mode = Some(value.parse().map_err(|_| Invalid("invalid TLS mode"))?);
            }
            "compression" => {
                let algorithms = compression::Algorithms::from_csv(&value).map_err(Invalid)?;
                self.compression = Some(compression::Options::new(algorithms, 3).map_err(Invalid)?);
            }
            "multi_statements" => self.multi = boolean()?,
            "local_infile" => self.local = boolean()?,
            "charset" => self.charset = Some(value),
            "collation" => self.collation = Some(value),
            "autocommit" => self.autocommit = boolean()?,
            "sql_mode" => self.sql_mode = Some(value),
            "connect_timeout" => self.timeouts.connect = Some(duration(&value)?),
            "read_timeout" => self.timeouts.read = Some(duration(&value)?),
            "write_timeout" => self.timeouts.write = Some(duration(&value)?),
            "operation_timeout" => self.timeouts.operation = Some(duration(&value)?),
            "tcp_keepalive" => {
                if !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Invalid("invalid tcp_keepalive"));
                }
                self.keepalive = Some(
                    value
                        .parse::<u16>()
                        .ok()
                        .filter(|seconds| (1..=32767).contains(seconds))
                        .ok_or(Invalid("tcp_keepalive must be in 1..=32767"))?,
                );
            }
            "decode_json" => self.decode.decode_json = boolean()?,
            "decode_geometry" => self.decode.decode_geometry = boolean()?,
            "decode_vector" => self.decode.decode_vector = boolean()?,
            "decode_set" => self.decode.decode_set = boolean()?,
            "decode_bit" => self.decode.decode_bit = boolean()?,
            "use_decimal" => self.decode.use_decimal = boolean()?,
            "use_timedelta" => self.decode.use_timedelta = boolean()?,
            "decode_text_strict" => self.decode.decode_text_strict = boolean()?,
            "decode_date_strict" => self.decode.decode_date_strict = boolean()?,
            "max_allowed_packet" => self.limits.max_allowed_packet = size()?,
            "max_received_packet" => self.limits.max_received_packet = size()?,
            "result_memory_limit" => self.limits.result_memory_limit = size()?,
            "total_result_memory_limit" => self.limits.total_result_memory_limit = size()?,
            _ => return Err(Invalid("unknown query key")),
        }
        Ok(())
    }

    /// Validate the final settings and bind the TLS target without I/O.
    ///
    /// # Errors
    /// Returns a redacted parse error or an unmodified interruption.
    pub fn finish<E>(
        mut self,
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<ConnectConfig, UrlError<E>> {
        check().map_err(UrlError::Interrupted)?;
        if self.escape.is_some() {
            return Err(Invalid("incomplete percent escape"));
        }
        match self.part {
            Part::Host | Part::Port | Part::AfterBracket => self.end_endpoint()?,
            Part::Database => self.end_database()?,
            Part::Value | Part::Timeout(_) => self.end_value()?,
            _ => return Err(Invalid("incomplete URL")),
        }
        let endpoint = match self.socket {
            Some(_) if self.keepalive.is_some() => {
                return Err(Invalid("unix_socket conflicts with tcp_keepalive"));
            }
            Some(path) if self.host.is_empty() && self.port.is_none() => {
                Endpoint::Unix(path.into())
            }
            None if !self.host.is_empty() => Endpoint::Tcp {
                host: self.host,
                port: self.port.unwrap_or(3306),
                keepalive: Some(self.keepalive.unwrap_or(DEFAULT_TCP_KEEPALIVE_SECS)),
            },
            _ => return Err(Invalid("expected either a host or a Unix socket")),
        };
        let limits = self.limits;
        if !(1..=1024 * MIB).contains(&limits.max_allowed_packet)
            || !(1..=1024 * MIB).contains(&limits.max_received_packet)
            || !(1..=isize::MAX as usize).contains(&limits.result_memory_limit)
            || !(1..=isize::MAX as usize).contains(&limits.total_result_memory_limit)
        {
            return Err(Invalid("invalid packet or memory limits"));
        }
        let encoding = charset::resolve(self.charset.as_deref(), self.collation.as_deref())
            .map_err(|_| Invalid("invalid charset or collation"))?;
        let tls_policy = match self.mode {
            None => TlsPolicy::default_auto(),
            mode => TlsPolicy::new(
                mode,
                Version::Tls12,
                None,
                CaMode::Replace,
                None,
                None,
                None,
            )
            .map_err(TlsEndpointError::Config)?,
        };
        let mut server_timeouts: [Option<ServerTimeout>; 4] = Default::default();
        for (dest, decimal) in server_timeouts.iter_mut().zip(self.server) {
            *dest = decimal.convert(limits.max_allowed_packet, &mut check)?;
        }
        initialize::check_settings_limit(
            encoding,
            self.autocommit,
            self.sql_mode.as_deref(),
            &server_timeouts,
            limits.max_allowed_packet,
            &mut check,
        )
        .map_err(|err| match err {
            SettingsError::Wire(w) => UrlError::Wire(w),
            SettingsError::Interrupted(e) => UrlError::Interrupted(e),
        })?;
        Ok(ConnectConfig::new(ConnectInputs {
            user: self.user,
            password: (!self.password.is_empty()).then(|| Arc::new(self.password)),
            endpoint,
            database: self.database,
            tls_policy: Arc::new(tls_policy),
            server_public_key: None,
            compression: self.compression,
            multi_statements: self.multi,
            local_infile: self.local,
            encoding,
            autocommit: self.autocommit,
            sql_mode: self.sql_mode,
            init_sql: Arc::default(),
            timeouts: self.timeouts,
            server_timeouts,
            decode: self.decode,
            limits,
        })?)
    }
}

impl Default for UrlParser {
    fn default() -> Self {
        Self::new()
    }
}

fn duration<E>(value: &str) -> Result<Duration, UrlError<E>> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let invalid = || Invalid("invalid client timeout");
    let duration = if let Some((whole, fraction)) = value.split_once('.') {
        if !digits(whole) || !digits(fraction) {
            return Err(invalid());
        }
        let seconds = value.parse::<f64>().map_err(|_| invalid())?;
        if seconds < 1e-9 {
            return Err(invalid());
        }
        Duration::try_from_secs_f64(seconds).map_err(|_| invalid())?
    } else {
        if !digits(value) {
            return Err(invalid());
        }
        Duration::from_secs(value.parse().map_err(|_| invalid())?)
    };
    if duration.is_zero() || Instant::now().checked_add(duration).is_none() {
        return Err(invalid());
    }
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use initialize::TimeoutView;

    const FOUR: &str =
        "net_read_timeout=1&net_write_timeout=2&wait_timeout=3&innodb_lock_wait_timeout=4";

    fn reject(url: &str) {
        assert!(
            matches!(parse_url(url), Err(Invalid(_) | UrlError::Tls(_))),
            "accepted {url}"
        );
    }

    #[test]
    fn tcp_keepalive_is_a_unique_tcp_only_integer() {
        for seconds in [1, 120, 32767] {
            let config = parse_url(&format!("mysql://u@h?tcp_keepalive={seconds}")).unwrap();
            assert_eq!(config.inputs().endpoint.tcp_keepalive(), Some(seconds));
        }
        for value in [
            "",
            "none",
            "true",
            "1.0",
            "+1",
            "-1",
            "0",
            "32768",
            "65536",
            "1&tcp_keepalive=1",
        ] {
            reject(&format!("mysql://u@h?tcp_keepalive={value}"));
        }
        reject("mysql://u@?unix_socket=/tmp/m&tcp_keepalive=1");
        reject("mysql://u@?tcp_keepalive=1&unix_socket=/tmp/m");
    }

    #[test]
    fn defaults() {
        let cfg = parse_url("MySQL://app@host/").unwrap();
        let c = cfg.inputs();
        assert_eq!(c.user, "app");
        assert!(c.database.is_none() && c.password.is_none() && c.server_public_key.is_none());
        assert!(
            matches!(&c.endpoint,Endpoint::Tcp{host,port:3306,keepalive:Some(60)} if host=="host")
        );
        assert!(c.tls_policy.mode().is_none() && c.compression.is_none());
        assert!(c.multi_statements && !c.local_infile && c.autocommit);
        assert!(c.sql_mode.is_none() && c.init_sql.is_empty());
        assert_eq!(
            c.encoding.collation.name,
            charset::resolve(None, None).unwrap().collation.name
        );
        assert_eq!(c.timeouts.connect, Some(Duration::from_secs(10)));
        assert_eq!(
            [c.timeouts.read, c.timeouts.write, c.timeouts.operation],
            [None; 3]
        );
        assert!(c.server_timeouts.iter().all(Option::is_none));
        let d = c.decode;
        assert!(
            !d.decode_json
                && !d.decode_geometry
                && !d.decode_vector
                && !d.decode_set
                && !d.decode_bit
        );
        assert!(d.use_decimal && d.use_timedelta && d.decode_text_strict && d.decode_date_strict);
        let l = c.limits;
        assert_eq!(
            [
                l.max_allowed_packet,
                l.max_received_packet,
                l.result_memory_limit,
                l.total_result_memory_limit
            ],
            [64, 64, 256, 512].map(|n| n * MIB)
        );
    }

    #[test]
    fn all_query_options() {
        let url = format!(
            "mysql://app@/db?unix_socket=%2Ftmp%2Fm&ssl_mode=DISABLED&compression=zlib&multi_statements=false&local_infile=TRUE&charset=utf8mb4&collation=utf8mb4_bin&autocommit=False&sql_mode=ANSI&connect_timeout=10.25&read_timeout=0.5&write_timeout=3&operation_timeout=0.000000001&{FOUR}&decode_json=true&decode_geometry=true&decode_vector=true&decode_set=true&decode_bit=true&use_decimal=false&use_timedelta=false&decode_text_strict=false&decode_date_strict=false&max_allowed_packet=1GB&max_received_packet=2M&result_memory_limit=3KB&total_result_memory_limit=4K"
        );
        let cfg = parse_url(&url).unwrap();
        let c = cfg.inputs();
        assert!(matches!(&c.endpoint,Endpoint::Unix(p) if p.to_str()==Some("/tmp/m")));
        assert_eq!(c.tls_policy.mode(), Some(Mode::Disabled));
        let compression = c.compression.unwrap();
        assert_eq!(compression.zstd_level(), 3);
        assert!(compression.algorithms().names().eq(["zlib"]));
        assert!(!c.multi_statements && c.local_infile && !c.autocommit);
        assert_eq!(c.encoding.charset.name, "utf8mb4");
        assert_eq!(c.encoding.collation.name, "utf8mb4_bin");
        assert_eq!(c.sql_mode.as_deref(), Some("ANSI"));
        let t = c.timeouts;
        assert_eq!(
            [t.connect, t.read, t.write, t.operation],
            [10250000000, 500000000, 3000000000, 1].map(|n| Some(Duration::from_nanos(n)))
        );
        for (i, v) in c.server_timeouts.iter().enumerate() {
            assert!(
                matches!(v.as_ref().unwrap().view(),TimeoutView::Small(n) if n.get()==i as u128+1)
            );
        }
        let d = c.decode;
        assert!(
            d.decode_json && d.decode_geometry && d.decode_vector && d.decode_set && d.decode_bit
        );
        assert!(
            !d.use_decimal && !d.use_timedelta && !d.decode_text_strict && !d.decode_date_strict
        );
        let l = c.limits;
        assert_eq!(
            [
                l.max_allowed_packet,
                l.max_received_packet,
                l.result_memory_limit,
                l.total_result_memory_limit
            ],
            [1024 * MIB, 2 * MIB, 3072, 4096]
        );
    }

    #[test]
    fn strict_components() {
        let cfg = parse_url("mysql://a+%2B:p:a%40%2B+@host/%252F%2F?sql_mode=").unwrap();
        let c = cfg.inputs();
        assert_eq!(c.user, "a++");
        assert_eq!(c.password.as_ref().unwrap().as_slice(), b"p:a@++");
        assert_eq!(c.database.as_deref(), Some("%2F/"));
        assert_eq!(c.sql_mode.as_deref(), Some(""));
        for bad in [
            "%00",
            "%FF",
            "%",
            "%0",
            "%G0",
            "%c0%80",
            "%ed%a0%80",
            "%f4%90%80%80",
            "\0",
            "\r",
            "\n",
        ] {
            for url in [
                format!("mysql://u{bad}@h"),
                format!("mysql://u:p{bad}@h"),
                format!("mysql://u@h/{bad}"),
                format!("mysql://u@h?sql_mode={bad}"),
            ] {
                reject(&url);
            }
        }
        for url in [
            "mysqls://u@h",
            "mysql+sqlaero://u@h",
            "mysql://h",
            "mysql://@h",
            "mysql://u:@h",
            "mysql://u@h@h",
            "mysql://u@",
            "mysql://u@/db",
            "mysql://u:p/db@h",
        ] {
            reject(url);
        }
        for suffix in [
            "/a b",
            "/a[b]",
            "/a\tb",
            "?",
            "#",
            "#x",
            "/db?",
            "/a/b",
            "/db/",
            "//",
            "?&a=1",
            "?sql_mode=&&charset=utf8",
            "?sql_mode=&",
            "?sql_mode",
            "?charset=utf8&char%73et=utf8",
        ] {
            reject(&format!("mysql://u@h{suffix}"));
        }
    }

    #[test]
    fn keys_and_values() {
        for key in KEYS {
            if key != "sql_mode" {
                reject(&format!("mysql://u@h?{key}="));
            }
        }
        for key in [
            "user",
            "password",
            "host",
            "port",
            "database",
            "ssl",
            "init_sql",
            "server_public_key",
            "ssl_ca_file",
            "ssl_cert",
            "ssl_key",
            "other",
            "Charset",
            "",
        ] {
            reject(&format!("mysql://u@h?{key}=x"));
        }
        for option in [
            "ssl_mode=%20required",
            "ssl_mode=required%20",
            "ssl_mode=auto",
            "compression=no",
            "charset=bad",
            "charset=latin1&collation=utf8mb4_bin",
            "max_allowed_packet=0",
            "max_received_packet=1073741825",
            "result_memory_limit=0",
            "total_result_memory_limit=0",
            "max_allowed_packet=2GB",
        ] {
            reject(&format!("mysql://u@h?{option}"));
        }
        for value in ["0", "1", "yes", "no", "%20true", "false%20"] {
            reject(&format!("mysql://u@h?decode_json={value}"));
        }
        for value in [
            "1e-3",
            "1E2",
            "none",
            "-1",
            "+1",
            "0",
            "nan",
            "inf",
            ".5",
            "5.",
            "0.0000000009",
            "1%20",
            "%201",
            "18446744073709551616",
        ] {
            reject(&format!("mysql://u@h?read_timeout={value}"));
        }
        for value in ["0", "000", "-1", "+1", "1.0", "1e2", "1%20", "no"] {
            reject(&format!("mysql://u@h?wait_timeout={value}"));
        }
        assert!(parse_url("mysql://u@h?max_allowed_packet=1").is_ok());
    }

    #[test]
    fn result_memory_platform_bounds() {
        let max = isize::MAX as usize;
        let result = "result_memory_limit";
        let total = "total_result_memory_limit";
        for (query, expected_result, expected_total) in [
            (format!("{result}=1"), 1, 512 * MIB),
            (format!("{total}=1"), 256 * MIB, 1),
            (format!("{total}=64MB"), 256 * MIB, 64 * MIB),
            (format!("{result}=600MB"), 600 * MIB, 512 * MIB),
            (format!("{result}=4MB&{total}=2MB"), 4 * MIB, 2 * MIB),
            (format!("{total}=2MB&{result}=4MB"), 4 * MIB, 2 * MIB),
            (format!("{result}={max}"), max, 512 * MIB),
            (format!("{total}={max}"), 256 * MIB, max),
            (format!("{result}={max}&{total}={max}"), max, max),
            (format!("{total}={max}&{result}={max}"), max, max),
        ] {
            let parsed = parse_url(&format!("mysql://app@host?{query}")).unwrap();
            let limits = parsed.inputs().limits;
            assert_eq!(limits.result_memory_limit, expected_result, "{query}");
            assert_eq!(limits.total_result_memory_limit, expected_total, "{query}");
        }

        let secret = "LIMIT_TEST_SECRET_7349";
        for value in [0, max + 1, usize::MAX] {
            for (field, other) in [(result, total), (total, result)] {
                for query in [
                    format!("{field}={value}"),
                    format!("{field}={value}&{other}=1"),
                    format!("{other}=1&{field}={value}"),
                    format!("{field}={value}&{other}={value}"),
                ] {
                    let url = format!("mysql://app:{secret}@host?{query}");
                    let error = parse_url(&url).unwrap_err();
                    assert!(matches!(error, UrlError::Invalid(_)));
                    assert!(!format!("{error} {error:?}").contains(secret));
                }
            }
        }
    }

    #[test]
    fn endpoints() {
        for (suffix, expected) in [("", 3306), (":3307", 3307)] {
            let cfg = parse_url(&format!("mysql://u@[::1]{suffix}")).unwrap();
            assert!(
                matches!(&cfg.inputs().endpoint,Endpoint::Tcp{host,port,..} if host=="::1"&&*port==expected)
            );
        }
        for bad in [
            "[::%31]",
            "[::1",
            "[1]",
            "[::1]x",
            "::1",
            "%3A%3A1",
            "h%3A1",
            "h]",
            "h[",
            "h:",
            "h:0",
            "h:+1",
            "h:-1",
            "h:65536",
            "h: 1",
            "h:%31",
            ":1",
            ":1?unix_socket=x",
            "h?unix_socket=x",
            "h:1?unix_socket=x",
        ] {
            reject(&format!("mysql://u@{bad}"));
        }
        assert!(parse_url("mysql://u@?unix_socket=/tmp/m").is_ok());
    }

    #[test]
    fn merged_settings() {
        for (extra, width) in [
            ("", 882),
            ("&sql_mode=ANSI&autocommit=false", 919),
            ("&collation=utf8mb4_bin", 868),
        ] {
            for limit in [width - 1, width] {
                for query in [
                    format!("{FOUR}{extra}&max_allowed_packet={limit}"),
                    format!("max_allowed_packet={limit}&{FOUR}{extra}"),
                ] {
                    let result = parse_url(&format!("mysql://u@h?{query}"));
                    if limit == width {
                        result.unwrap();
                    } else {
                        assert!(matches!(
                            result,
                            Err(UrlError::Wire(WireError::Limit { .. }))
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn wide_magnitudes_and_cancellation() {
        for (digits, expected) in [
            (u128::MAX.to_string(), None),
            (
                "340282366920938463463374607431768211456".into(),
                Some(vec![0, 0, 0, 0, 1]),
            ),
            (
                format!("1{}", "0".repeat(150)),
                Some(num_bigint::BigUint::from(10u8).pow(150).to_u32_digits()),
            ),
        ] {
            let cfg = parse_url(&format!("mysql://u@h?wait_timeout=000{digits}")).unwrap();
            match cfg.inputs().server_timeouts[2].as_ref().unwrap().view() {
                TimeoutView::Small(n) => {
                    assert!(expected.is_none());
                    assert_eq!(n.get(), u128::MAX);
                }
                TimeoutView::Large(words) => assert_eq!(words, expected.unwrap()),
            }
        }
        for url in [
            format!("mysql://u@h?wait_timeout={}", "9".repeat(300)),
            format!("mysql://u:{}@h", "%41".repeat(5000)),
        ] {
            let token = Arc::new(());
            let mut calls = 0;
            let result = parse_url_checked(url.as_bytes().chunks(1), || {
                calls += 1;
                if calls == 3 {
                    Err(token.clone())
                } else {
                    Ok(())
                }
            });
            assert!(matches!(result,Err(UrlError::Interrupted(e)) if Arc::ptr_eq(&e,&token)));
        }
    }

    #[test]
    fn fragment_equivalence() {
        for url in [
            "mysql://用户:p%40密@[::1]:3307/a%2Fb?sql_mode=%E2%82%AC&wait_timeout=12",
            "mysql://u:p%xx@h",
            "mysql://u@h?charset=utf8&char%73et=x",
            "mysql://u@h/db%",
            "mysql://u@h?",
        ] {
            let bytes = url.as_bytes();
            let snapshot = |result: Result<ConnectConfig, UrlError>| {
                result
                    .map(|cfg| {
                        let c = cfg.inputs();
                        (
                            c.user.clone(),
                            c.password.as_ref().map(|p| p.to_vec()),
                            c.database.clone(),
                            c.sql_mode.clone(),
                            matches!(&c.endpoint,Endpoint::Tcp{host,port:3307,..} if host=="::1"),
                            c.server_timeouts[2].is_some(),
                        )
                    })
                    .map_err(|e| e.to_string())
            };
            let expected = snapshot(parse_url(url));
            assert_eq!(expected.is_ok(), url.contains("用户"));
            for i in 0..=bytes.len() {
                assert_eq!(
                    snapshot(parse_url_checked([&bytes[..i], &bytes[i..]], || Ok(()))),
                    expected
                );
            }
            assert_eq!(
                snapshot(parse_url_checked(bytes.chunks(1), || Ok(()))),
                expected
            );
        }
    }

    #[test]
    fn password_growth_and_final_budget() {
        let password = "密+%40".repeat(3000);
        let url = format!("mysql://app:{password}@host/db");
        let cfg = parse_url_checked(url.as_bytes().chunks(7), || Ok::<_, ()>(())).unwrap();
        assert_eq!(
            cfg.inputs().password.as_ref().unwrap().as_slice(),
            "密+@".repeat(3000).as_bytes()
        );
        let huge = "9".repeat(1000);
        let url = format!("mysql://u@h?wait_timeout={huge}&max_allowed_packet=900");
        let mut calls = 0;
        let result = parse_url_checked([url], || {
            calls += 1;
            Ok::<_, ()>(())
        });
        assert!(matches!(
            result,
            Err(UrlError::Wire(WireError::Limit { .. }))
        ));
        // Only the scanner and finish checks ran. No magnitude conversion.
        assert_eq!(calls, 2);
        assert!(matches!(
            parse_url("mysql://u@?unix_socket=/tmp/m&ssl_mode=VERIFY_IDENTITY"),
            Err(UrlError::Tls(_))
        ));
    }

    #[test]
    fn errors_are_redacted() {
        let secret = "PRIVATE_TOKEN_8944517";
        for suffix in [
            "%ff@host",
            "@host@host",
            "@host/#PRIVATE_TOKEN_8944517",
            "@host?password=x",
            "@host?wait_timeout=1&max_allowed_packet=1",
            "@bad!host",
            "@host?sql_mode=%",
        ] {
            let err = parse_url(&format!("mysql://app:{secret}{suffix}")).unwrap_err();
            assert!(!format!("{err} {err:?}").contains(secret));
        }
        let err = parse_url_checked(["mysql://app@host"], || Err(secret)).unwrap_err();
        assert!(!format!("{err} {err:?}").contains(secret));
        let err: UrlError = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err().into();
        assert!(matches!(err, UrlError::Allocation(_)));
    }
}
