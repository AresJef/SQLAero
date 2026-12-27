//! Strict keyword parsing and immutable, reusable connection settings.
#![deny(unsafe_code)]

use crate::{
    compression::{self, Compression},
    config::{self, Ssl},
    connection::server_timeout_magnitude,
    control, errors, py_util,
    target::mysql::command,
};
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyInt, PyString, PyTuple, PyType},
};
use sqlaero_core::{
    charset,
    config::{
        connect::{
            ClientTimeouts, ConnectConfig, ConnectInputs, PacketAndMemoryLimits, validate_host,
        },
        url::{UrlError, UrlParser},
    },
    protocol::framing::{MAX_MESSAGE_PAYLOAD, WireError},
    result::decode::Options,
    session::{
        connect::{Endpoint, PublicKeySource, prepare_server_key},
        initialize::{self, ServerTimeout, SettingsError, TimeoutView},
    },
    transport::{
        deadline::{IoBudget, TimeoutKind},
        tls::TlsPolicy,
    },
};
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

macro_rules! define_raw_connect_args {
    ($($name:ident),+ $(,)?) => {
        #[cfg(test)]
        const CANONICAL_PARAM_NAMES: [&str; 39] = [$(stringify!($name)),+];

        #[derive(Default)]
        pub(crate) struct RawConnectArgs<'py> {
            $($name: Option<Bound<'py, PyAny>>,)+
        }

        impl<'py> RawConnectArgs<'py> {
            pub(crate) fn from_kwargs(
                py: Python<'py>,
                kwargs: Option<&Bound<'py, PyDict>>,
                caller: &str,
            ) -> PyResult<Self> {
                let mut args = Self::default();
                if let Some(kwargs) = kwargs {
                    for (key, value) in kwargs.iter() {
                        let name = config::kwarg_name(&key)?;
                        let slot = match name {
                            $(stringify!($name) => &mut args.$name,)+
                            _ => return Err(errors::builtin_format::<PyTypeError>(
                                py, format_args!("{caller}() got an unexpected keyword argument '{name}'"),
                            )),
                        };
                        *slot = Some(value);
                    }
                }
                Ok(args)
            }
        }
    }
}
define_raw_connect_args!(
    user,
    password,
    host,
    port,
    database,
    unix_socket,
    ssl,
    server_public_key,
    compression,
    multi_statements,
    local_infile,
    charset,
    collation,
    autocommit,
    sql_mode,
    init_sql,
    connect_timeout,
    read_timeout,
    write_timeout,
    operation_timeout,
    tcp_keepalive,
    net_read_timeout,
    net_write_timeout,
    wait_timeout,
    innodb_lock_wait_timeout,
    decode_json,
    decode_geometry,
    decode_vector,
    decode_set,
    decode_bit,
    use_decimal,
    use_timedelta,
    decode_text_strict,
    decode_date_strict,
    max_allowed_packet,
    max_received_packet,
    result_memory_limit,
    total_result_memory_limit,
    statement_cache_size
);

pub(crate) enum ParseMode<'a> {
    Options(Option<&'a ConnectOptions>),
    DirectConnect(Instant),
    AsyncDirectConnect,
}

pub(crate) struct Parsed {
    pub(crate) inputs: ConnectInputs,
    pub(crate) budget: IoBudget,
    pub(crate) direct_tls: Option<sqlaero_core::session::connect::ConnectTls>,
    pub(crate) diagnostic_name: Option<String>,
    pub(crate) raw_key: Option<PublicKeySource>,
    ssl: Option<Py<Ssl>>,
    compression: Option<Py<Compression>>,
}

fn check_platform(_py: Python<'_>, _unix: bool) -> PyResult<()> {
    #[cfg(windows)]
    if _unix {
        return Err(errors::builtin_message::<PyValueError>(
            _py,
            "unix_socket is unsupported on Windows; use host and port",
        ));
    }
    Ok(())
}

fn settings_error(py: Python<'_>, error: WireError) -> PyErr {
    match error {
        WireError::Limit { .. } => errors::builtin_format::<PyValueError>(
            py,
            format_args!("connection settings exceed max_allowed_packet: {error}"),
        ),
        error => errors::wire(py, error),
    }
}

pub(crate) fn copy_timeout(
    py: Python<'_>,
    value: Option<&ServerTimeout>,
) -> PyResult<Option<ServerTimeout>> {
    value
        .map(ServerTimeout::try_clone)
        .transpose()
        .map_err(|e| errors::wire(py, e))
}

impl RawConnectArgs<'_> {
    pub(crate) fn parse(&self, py: Python<'_>, mode: ParseMode<'_>) -> PyResult<Parsed> {
        let (base, started) = match mode {
            ParseMode::AsyncDirectConnect => (None, None),
            ParseMode::Options(base) => (base, None),
            ParseMode::DirectConnect(start) => (None, Some(start)),
        };
        let old = base.map(ConnectOptions::inputs);
        if self.user.is_none() && old.is_none() {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "missing required keyword-only argument: 'user'",
            ));
        }
        let user = match self.user.as_ref() {
            Some(value) => config::text(value, "user", false)?,
            None => py_util::copy_str(
                py,
                &old.ok_or_else(|| errors::internal_state(py, "missing options base"))?
                    .user,
            )?,
        };
        let password = match self.password.as_ref() {
            None => old.and_then(|v| v.password.clone()),
            Some(v) => config::secret_utf8(
                py,
                "password",
                config::optional_text(Some(v), "password", false),
            )?
            .map(|s| Arc::new(Zeroizing::new(s.into_bytes()))),
        };
        let explicit_tcp =
            self.host.is_some() || self.port.is_some() || self.tcp_keepalive.is_some();
        let (host, port, keepalive) = match old.map(|v| &v.endpoint) {
            Some(Endpoint::Tcp {
                host,
                port,
                keepalive,
            }) => (host.as_str(), *port, *keepalive),
            _ => (
                "127.0.0.1",
                3306,
                Some(sqlaero_core::transport::socket::DEFAULT_TCP_KEEPALIVE_SECS),
            ),
        };
        let host = self.host.as_ref().map_or_else(
            || py_util::copy_str(py, host),
            |v| config::text(v, "host", false),
        )?;
        validate_host(&host)
            .map_err(|e| errors::builtin_format::<PyValueError>(py, format_args!("{e}")))?;
        let port = self.port.as_ref().map_or(Ok(port), |v| {
            config::bounded_positive(v, "port", || {
                errors::builtin_message::<PyValueError>(py, "port must be an integer in 1..=65535")
            })
        })?;
        let optional =
            |value: Option<&Bound<'_, PyAny>>, name, empty, previous: Option<&str>| match value {
                None => previous.map(|s| py_util::copy_str(py, s)).transpose(),
                Some(v) => config::optional_text(Some(v), name, empty),
            };
        let database = optional(
            self.database.as_ref(),
            "database",
            false,
            old.and_then(|v| v.database.as_deref()),
        )?;
        let socket = self.unix_socket.as_ref().filter(|value| !value.is_none());
        let socket_path = match socket {
            Some(value) if value.is_instance_of::<PyString>() => {
                Some(config::path(value, "unix_socket")?)
            }
            Some(value) => {
                config::check_path(value, "unix_socket")?;
                None
            }
            None => None,
        };
        let ssl = match self.ssl.as_ref() {
            None => base.and_then(|v| v.ssl.as_ref().map(|s| s.clone_ref(py))),
            Some(v) if v.is_none() => None,
            Some(v) => {
                let ssl = v.cast::<Ssl>().map_err(|_| {
                    errors::builtin_message::<PyTypeError>(
                        py,
                        "ssl must be an SSL instance or None",
                    )
                })?;
                Some(ssl.clone().unbind())
            }
        };
        let tls_policy = match (self.ssl.as_ref(), old) {
            (None, Some(v)) => v.tls_policy.clone(),
            _ => ssl.as_ref().map_or_else(
                || Arc::new(TlsPolicy::default_auto()),
                |s| s.get().policy.clone(),
            ),
        };
        let key = self
            .server_public_key
            .as_ref()
            .filter(|value| !value.is_none());
        let mut raw_key = match key {
            Some(value)
                if value.is_instance_of::<pyo3::types::PyBytes>()
                    || value.is_instance_of::<PyString>() =>
            {
                config::public_key(Some(value))?
            }
            Some(value) => {
                config::check_path(value, "server_public_key")?;
                None
            }
            None => None,
        };
        let timeout = |value: Option<&Bound<'_, PyAny>>, name, default| match value {
            Some(v) => config::timeout(Some(v), name),
            None => Ok(default),
        };
        // Preserve the deadline during long compression and init_sql scans.
        // Surface a bad timeout only at its declaration position.
        let connect_timeout = timeout(
            self.connect_timeout.as_ref(),
            "connect_timeout",
            old.map_or(Some(Duration::from_secs(10)), |v| v.timeouts.connect),
        );
        let budget = match (started, &connect_timeout) {
            (Some(start), Ok(total)) => {
                IoBudget::starting_at(start, TimeoutKind::Connect, *total, None, None)
            }
            _ => IoBudget::new(TimeoutKind::Connect, None, None, None),
        };
        let stage = |e| {
            if started.is_some() {
                errors::at(py, e, "connect")
            } else {
                e
            }
        };
        let (compression, cache) = match (self.compression.as_ref(), base) {
            (None, Some(base)) => (
                base.inputs().compression,
                base.compression_cache.get().map(|v| v.clone_ref(py)),
            ),
            (value, _) => compression::parse_optional(value, Some(&budget))
                .map_err(stage)?
                .map_or((None, None), |(v, c)| (Some(v), c)),
        };
        let boolean = |value: Option<&Bound<'_, PyAny>>, name, default| {
            value.map_or(Ok(default), |v| config::boolean(v, name))
        };
        let multi_statements = boolean(
            self.multi_statements.as_ref(),
            "multi_statements",
            old.is_none_or(|v| v.multi_statements),
        )?;
        let local_infile = boolean(
            self.local_infile.as_ref(),
            "local_infile",
            old.is_some_and(|v| v.local_infile),
        )?;
        let charset = config::optional_text(self.charset.as_ref(), "charset", false)?;
        let catalog_error = |e| errors::builtin_format::<PyValueError>(py, format_args!("{e}"));
        let selected = charset
            .as_deref()
            .map(|name| charset::resolve(Some(name), None))
            .transpose()
            .map_err(catalog_error)?;
        let collation = config::optional_text(self.collation.as_ref(), "collation", false)?;
        let collated = collation
            .as_deref()
            .map(|name| charset::resolve(None, Some(name)))
            .transpose()
            .map_err(catalog_error)?;
        let autocommit = boolean(
            self.autocommit.as_ref(),
            "autocommit",
            old.is_none_or(|v| v.autocommit),
        )?;
        let sql_mode = optional(
            self.sql_mode.as_ref(),
            "sql_mode",
            true,
            old.and_then(|v| v.sql_mode.as_deref()),
        )?;
        let init_sql = match (self.init_sql.as_ref(), old) {
            (None, Some(old)) => old.init_sql.clone(),
            (value, _) => Arc::new(command::init_sql(value, &budget).map_err(stage)?),
        };
        let timeouts = ClientTimeouts {
            connect: connect_timeout?,
            read: timeout(
                self.read_timeout.as_ref(),
                "read_timeout",
                old.and_then(|v| v.timeouts.read),
            )?,
            write: timeout(
                self.write_timeout.as_ref(),
                "write_timeout",
                old.and_then(|v| v.timeouts.write),
            )?,
            operation: timeout(
                self.operation_timeout.as_ref(),
                "operation_timeout",
                old.and_then(|v| v.timeouts.operation),
            )?,
        };
        let budget = match started {
            Some(start) => IoBudget::starting_at(
                start,
                TimeoutKind::Connect,
                timeouts.connect,
                timeouts.read,
                timeouts.write,
            ),
            None => IoBudget::new(TimeoutKind::Connect, None, None, None),
        };
        let keepalive = match &self.tcp_keepalive {
            None => keepalive,
            Some(value) if value.is_none() => None,
            Some(value) => {
                let seconds: i16 = config::bounded_positive(value, "tcp_keepalive", || {
                    errors::builtin_message::<PyValueError>(
                        py,
                        "tcp_keepalive must be in 1..=32767",
                    )
                })?;
                Some(seconds as u16)
            }
        };
        let timeout_values = [
            &self.net_read_timeout,
            &self.net_write_timeout,
            &self.wait_timeout,
            &self.innodb_lock_wait_timeout,
        ];
        for (name, value) in initialize::TIMEOUT_NAMES.iter().zip(timeout_values) {
            if let Some(value) = value.as_ref().filter(|v| !v.is_none()) {
                config::positive_int(value, name)?;
            }
        }
        let defaults = old.map(|v| v.decode).unwrap_or_default();
        let decode = Options {
            decode_json: boolean(
                self.decode_json.as_ref(),
                "decode_json",
                defaults.decode_json,
            )?,
            decode_geometry: boolean(
                self.decode_geometry.as_ref(),
                "decode_geometry",
                defaults.decode_geometry,
            )?,
            decode_vector: boolean(
                self.decode_vector.as_ref(),
                "decode_vector",
                defaults.decode_vector,
            )?,
            decode_set: boolean(self.decode_set.as_ref(), "decode_set", defaults.decode_set)?,
            decode_bit: boolean(self.decode_bit.as_ref(), "decode_bit", defaults.decode_bit)?,
            use_decimal: boolean(
                self.use_decimal.as_ref(),
                "use_decimal",
                defaults.use_decimal,
            )?,
            use_timedelta: boolean(
                self.use_timedelta.as_ref(),
                "use_timedelta",
                defaults.use_timedelta,
            )?,
            decode_text_strict: boolean(
                self.decode_text_strict.as_ref(),
                "decode_text_strict",
                defaults.decode_text_strict,
            )?,
            decode_date_strict: boolean(
                self.decode_date_strict.as_ref(),
                "decode_date_strict",
                defaults.decode_date_strict,
            )?,
        };
        let size = |value: Option<&Bound<'_, PyAny>>, name, default, max| {
            value.map_or(Ok(default), |v| config::bytes_limit(v, name, max))
        };
        let limits = PacketAndMemoryLimits {
            max_allowed_packet: size(
                self.max_allowed_packet.as_ref(),
                "max_allowed_packet",
                old.map_or(64 * 1024 * 1024, |v| v.limits.max_allowed_packet),
                MAX_MESSAGE_PAYLOAD,
            )?,
            max_received_packet: size(
                self.max_received_packet.as_ref(),
                "max_received_packet",
                old.map_or(64 * 1024 * 1024, |v| v.limits.max_received_packet),
                MAX_MESSAGE_PAYLOAD,
            )?,
            result_memory_limit: size(
                self.result_memory_limit.as_ref(),
                "result_memory_limit",
                old.map_or(256 * 1024 * 1024, |v| v.limits.result_memory_limit),
                isize::MAX as usize,
            )?,
            total_result_memory_limit: size(
                self.total_result_memory_limit.as_ref(),
                "total_result_memory_limit",
                old.map_or(512 * 1024 * 1024, |v| v.limits.total_result_memory_limit),
                isize::MAX as usize,
            )?,
            statement_cache_size: match &self.statement_cache_size {
                None => old.map_or(PacketAndMemoryLimits::DEFAULT_STATEMENT_CACHE_SIZE, |v| {
                    v.limits.statement_cache_size
                }),
                Some(value) => {
                    let max = PacketAndMemoryLimits::MAX_STATEMENT_CACHE_SIZE;
                    let integer = config::nonneg_int(value, "statement_cache_size")?;
                    let (number, overflow) = py_util::int_with_overflow(integer.as_any())?;
                    if overflow != 0 || number > i64::from(max) {
                        return Err(errors::builtin_format::<PyValueError>(
                            py,
                            format_args!("statement_cache_size must be in 0..={max}"),
                        ));
                    }
                    number as u16
                }
            },
        };
        // Only combinations and external preparation remain after all 39 fields.
        if socket.is_some() && explicit_tcp {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "unix_socket conflicts with explicitly provided host, port or tcp_keepalive",
            ));
        }
        let inherited_socket = old.and_then(|v| match &v.endpoint {
            endpoint @ Endpoint::Unix(_) if self.unix_socket.is_none() && !explicit_tcp => {
                Some(endpoint)
            }
            _ => None,
        });
        let unix = socket.is_some() || inherited_socket.is_some();
        check_platform(py, unix)?;
        if unix {
            tls_policy
                .check_mode(true)
                .map_err(|error| config::tls_config_error(py, error))?;
        }
        let encoding = match (selected, collated, old) {
            (Some(left), Some(right), _) if left.charset.name != right.charset.name => {
                return Err(catalog_error(charset::CatalogError::Mismatch));
            }
            (_, Some(value), _) | (Some(value), None, _) => value,
            (None, None, Some(previous)) if self.charset.is_none() => {
                if self.collation.is_none() {
                    previous.encoding
                } else {
                    charset::resolve(Some(previous.encoding.charset.name), None)
                        .map_err(catalog_error)?
                }
            }
            _ => charset::resolve(None, None).map_err(catalog_error)?,
        };
        let mut server_timeouts: [Option<ServerTimeout>; 4] = Default::default();
        for (index, (name, input)) in initialize::TIMEOUT_NAMES
            .iter()
            .zip(timeout_values)
            .enumerate()
        {
            server_timeouts[index] = match input {
                None => copy_timeout(py, old.and_then(|v| v.server_timeouts[index].as_ref()))?,
                Some(value) if value.is_none() => None,
                Some(value) => {
                    crate::connection::check_server_timeout_width(
                        value,
                        name,
                        limits.max_allowed_packet,
                        settings_error,
                    )?;
                    Some(server_timeout_magnitude(
                        py,
                        errors::SignedInteger::from_python(value)?,
                    )?)
                }
            };
        }
        initialize::check_settings_limit(
            encoding,
            autocommit,
            sql_mode.as_deref(),
            &server_timeouts,
            limits.max_allowed_packet,
            || control::check(py, &budget),
        )
        .map_err(|e| match e {
            SettingsError::Wire(e) => settings_error(py, e),
            SettingsError::Interrupted(e) => e,
        })?;
        control::check(py, &budget).map_err(stage)?;
        let endpoint = if let Some(path) = socket_path {
            Endpoint::Unix(path)
        } else if let Some(value) = socket {
            let path = config::checked_path(value, "unix_socket")?;
            control::check(py, &budget).map_err(stage)?;
            Endpoint::Unix(path)
        } else if let Some(endpoint) = inherited_socket {
            endpoint.try_clone().map_err(|_| errors::memory_error(py))?
        } else {
            Endpoint::Tcp {
                host,
                port,
                keepalive,
            }
        };
        if raw_key.is_none() && key.is_some() {
            raw_key = config::public_key(key)?;
            control::check(py, &budget).map_err(stage)?;
        }
        let server_public_key = if self.server_public_key.is_none() {
            old.and_then(|v| v.server_public_key.clone())
        } else if matches!(mode, ParseMode::Options(_)) {
            raw_key
                .take()
                .map(|source| {
                    py.detach(|| prepare_server_key(source))
                        .map_err(|e| errors::establish(py, e))
                })
                .transpose()?
        } else {
            None
        };
        let mut direct_tls = None;
        let mut diagnostic_name = None;
        if started.is_some() {
            let client = py
                .detach(|| tls_policy.resolve_client_config(unix))
                .map_err(|e| config::tls_config_error(py, e))?;
            let target = tls_policy
                .validate_endpoint(&endpoint)
                .map_err(|e| config::endpoint_error(py, e))?;
            if let Some(target) = target {
                diagnostic_name = target.diagnostic_name;
                let (minimum, maximum) = tls_policy.versions();
                direct_tls = Some(sqlaero_core::session::connect::ConnectTls {
                    minimum,
                    maximum,
                    name: target.name,
                    config: client
                        .ok_or_else(|| errors::internal_state(py, "missing TLS configuration"))?,
                });
            }
            control::check(py, &budget).map_err(stage)?;
        }
        Ok(Parsed {
            direct_tls,
            diagnostic_name,
            inputs: ConnectInputs {
                user,
                password,
                endpoint,
                database,
                tls_policy,
                server_public_key,
                compression,
                multi_statements,
                local_infile,
                encoding,
                autocommit,
                sql_mode,
                init_sql,
                timeouts,
                server_timeouts,
                decode,
                limits,
            },
            budget,
            raw_key,
            ssl,
            compression: cache,
        })
    }
}

/// Immutable connection settings. Only explicit key material is prepared here.
/// Connecting starts a new timeout budget and never mutates these settings.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct ConnectOptions {
    pub(crate) config: Arc<ConnectConfig>,
    ssl: Option<Py<Ssl>>,
    compression_cache: OnceLock<Py<Compression>>,
    init_sql_cache: OnceLock<Py<PyTuple>>,
    repr_cache: OnceLock<Py<PyString>>,
}
impl ConnectOptions {
    fn inputs(&self) -> &ConnectInputs {
        self.config.inputs()
    }
    fn wrap(
        config: Arc<ConnectConfig>,
        ssl: Option<Py<Ssl>>,
        compression: Option<Py<Compression>>,
    ) -> Self {
        Self {
            config,
            ssl,
            compression_cache: compression.map(OnceLock::from).unwrap_or_default(),
            init_sql_cache: OnceLock::new(),
            repr_cache: OnceLock::new(),
        }
    }
    // Check call shapes here so allocation failures during TypeError construction
    // propagate through the same fallible path as configuration errors.
    fn build<'py>(
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
        base: Option<&Self>,
        caller: &str,
    ) -> PyResult<Self> {
        let py = args.py();
        if !args.is_empty() {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "connection settings must be passed by keyword",
            ));
        }
        if let Some(base) = base
            && kwargs.is_none_or(|kw| kw.is_empty())
        {
            return Ok(Self::wrap(
                base.config.clone(),
                base.ssl.as_ref().map(|v| v.clone_ref(py)),
                base.compression_cache.get().map(|v| v.clone_ref(py)),
            ));
        }
        let parsed =
            RawConnectArgs::from_kwargs(py, kwargs, caller)?.parse(py, ParseMode::Options(base))?;
        let config =
            ConnectConfig::new(parsed.inputs).map_err(|e| config::endpoint_error(py, e))?;
        Ok(Self::wrap(Arc::new(config), parsed.ssl, parsed.compression))
    }
    fn server_timeout<'py>(
        &self,
        py: Python<'py>,
        index: usize,
    ) -> PyResult<Option<Bound<'py, PyInt>>> {
        self.inputs().server_timeouts[index]
            .as_ref()
            .map(|v| match v.view() {
                TimeoutView::Small(n) => py_util::int_u128(py, n.get()),
                TimeoutView::Large(words) => {
                    py_util::int_from_magnitude(py, false, words.iter().copied())
                }
            })
            .transpose()
    }
}
fn url_error(py: Python<'_>, e: UrlError<PyErr>) -> PyErr {
    match e {
        UrlError::Invalid(msg) => errors::builtin_message::<PyValueError>(py, msg),
        UrlError::Wire(e) => settings_error(py, e),
        UrlError::Tls(e) => config::endpoint_error(py, e),
        UrlError::Allocation(_) => errors::memory_error(py),
        UrlError::Interrupted(e) => e,
    }
}

#[pymethods]
impl ConnectOptions {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "ConnectOptions objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    #[new]
    #[pyo3(signature=(*args, **kwargs),text_signature="(*, user, password=None, host='127.0.0.1', port=3306, database=None, unix_socket=None, ssl=None, server_public_key=None, compression=None, multi_statements=True, local_infile=False, charset=None, collation=None, autocommit=True, sql_mode=None, init_sql=None, connect_timeout=10, read_timeout=None, write_timeout=None, operation_timeout=None, tcp_keepalive=60, net_read_timeout=None, net_write_timeout=None, wait_timeout=None, innodb_lock_wait_timeout=None, decode_json=False, decode_geometry=False, decode_vector=False, decode_set=False, decode_bit=False, use_decimal=True, use_timedelta=True, decode_text_strict=True, decode_date_strict=True, max_allowed_packet='64MB', max_received_packet='64MB', result_memory_limit='256MB', total_result_memory_limit='512MB', statement_cache_size=64)")]
    fn new<'py>(args: &Bound<'py, PyTuple>, kwargs: Option<&Bound<'py, PyDict>>) -> PyResult<Self> {
        Self::build(args, kwargs, None, "ConnectOptions")
    }

    /// Parse a mysql:// URL without contacting the server or loading system trust.
    #[classmethod]
    #[pyo3(signature = (*args, **kwargs), text_signature = "($cls, url)")]
    fn from_url<'py>(
        _cls: &Bound<'py, PyType>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Self> {
        let py = args.py();
        let invalid_shape = || {
            errors::builtin_message::<PyTypeError>(
                py,
                "from_url() requires exactly one argument named 'url'",
            )
        };
        let value = match (args.len(), kwargs) {
            (1, kw) if kw.is_none_or(|kw| kw.is_empty()) => args.get_item(0)?,
            (0, Some(kw)) if kw.len() == 1 => {
                let (key, value) = kw.iter().next().ok_or_else(invalid_shape)?;
                if config::kwarg_name(&key)? != "url" {
                    return Err(invalid_shape());
                }
                value
            }
            _ => return Err(invalid_shape()),
        };
        let url = value
            .cast::<PyString>()
            .map_err(|_| errors::builtin_message::<PyTypeError>(py, "url must be str"))?;
        let mut parser = UrlParser::new();
        let budget = IoBudget::new(TimeoutKind::Connect, None, None, None);
        let check = || control::check(py, &budget);
        let mut scratch = Zeroizing::new(String::new());
        crate::input::unicode::secret_fragments(
            url,
            &mut scratch,
            |py, error| config::secret_encoding_error(py, "url", error),
            |text| {
                parser
                    .push(text.as_bytes(), check)
                    .map_err(|e| url_error(py, e))
            },
        )?;
        drop(scratch);
        let config = Arc::new(parser.finish(check).map_err(|e| url_error(py, e))?);
        check_platform(py, matches!(config.inputs().endpoint, Endpoint::Unix(_)))?;
        let policy = &config.inputs().tls_policy;
        let ssl = policy
            .mode()
            .map(|_| Py::new(py, Ssl::from_policy(policy.clone())))
            .transpose()?;
        Ok(Self::wrap(config, ssl, None))
    }

    /// Return independent settings, retaining every omitted field.
    #[pyo3(signature=(*args, **kwargs),text_signature="($self, /, *, user=..., password=..., host=..., port=..., database=..., unix_socket=..., ssl=..., server_public_key=..., compression=..., multi_statements=..., local_infile=..., charset=..., collation=..., autocommit=..., sql_mode=..., init_sql=..., connect_timeout=..., read_timeout=..., write_timeout=..., operation_timeout=..., tcp_keepalive=..., net_read_timeout=..., net_write_timeout=..., wait_timeout=..., innodb_lock_wait_timeout=..., decode_json=..., decode_geometry=..., decode_vector=..., decode_set=..., decode_bit=..., use_decimal=..., use_timedelta=..., decode_text_strict=..., decode_date_strict=..., max_allowed_packet=..., max_received_packet=..., result_memory_limit=..., total_result_memory_limit=..., statement_cache_size=...)")]
    fn replace<'py>(
        &self,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Self> {
        Self::build(args, kwargs, Some(self), "replace")
    }
    /// Implement copy.replace with the same field rules as replace.
    #[pyo3(signature=(*args, **kwargs),text_signature="($self, /, *, user=..., password=..., host=..., port=..., database=..., unix_socket=..., ssl=..., server_public_key=..., compression=..., multi_statements=..., local_infile=..., charset=..., collation=..., autocommit=..., sql_mode=..., init_sql=..., connect_timeout=..., read_timeout=..., write_timeout=..., operation_timeout=..., tcp_keepalive=..., net_read_timeout=..., net_write_timeout=..., wait_timeout=..., innodb_lock_wait_timeout=..., decode_json=..., decode_geometry=..., decode_vector=..., decode_set=..., decode_bit=..., use_decimal=..., use_timedelta=..., decode_text_strict=..., decode_date_strict=..., max_allowed_packet=..., max_received_packet=..., result_memory_limit=..., total_result_memory_limit=..., statement_cache_size=...)")]
    fn __replace__<'py>(
        &self,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Self> {
        Self::build(args, kwargs, Some(self), "__replace__")
    }

    #[getter]
    fn user<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        PyString::from_bytes(py, self.inputs().user.as_bytes())
    }
    #[getter]
    fn has_password(&self) -> bool {
        self.inputs().password.is_some()
    }
    #[getter]
    fn host<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyString>>> {
        match &self.inputs().endpoint {
            Endpoint::Tcp { host, .. } => PyString::from_bytes(py, host.as_bytes()).map(Some),
            _ => Ok(None),
        }
    }
    #[getter]
    fn port<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyInt>>> {
        match self.inputs().endpoint {
            Endpoint::Tcp { port, .. } => py_util::int_u64(py, port.into()).map(Some),
            _ => Ok(None),
        }
    }
    #[getter]
    fn database<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyString>>> {
        self.inputs()
            .database
            .as_ref()
            .map(|s| PyString::from_bytes(py, s.as_bytes()))
            .transpose()
    }
    #[getter]
    fn unix_socket<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyString>>> {
        match &self.inputs().endpoint {
            Endpoint::Unix(path) => py_util::os_path_str(py, path).map(Some),
            _ => Ok(None),
        }
    }
    #[getter]
    fn ssl(&self, py: Python<'_>) -> Option<Py<Ssl>> {
        self.ssl.as_ref().map(|v| v.clone_ref(py))
    }
    #[getter]
    fn has_server_public_key(&self) -> bool {
        self.inputs().server_public_key.is_some()
    }
    #[getter]
    fn compression(&self, py: Python<'_>) -> PyResult<Option<Py<Compression>>> {
        self.inputs()
            .compression
            .map(|options| {
                py_util::once_try_init(&self.compression_cache, || {
                    Py::new(py, Compression::from_options(py, options)?)
                })
                .map(|v| v.clone_ref(py))
            })
            .transpose()
    }
    #[getter]
    fn charset<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        PyString::from_bytes(py, self.inputs().encoding.charset.name.as_bytes())
    }
    #[getter]
    fn collation<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        PyString::from_bytes(py, self.inputs().encoding.collation.name.as_bytes())
    }
    #[getter]
    fn sql_mode<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyString>>> {
        self.inputs()
            .sql_mode
            .as_ref()
            .map(|s| PyString::from_bytes(py, s.as_bytes()))
            .transpose()
    }
    #[getter]
    fn init_sql(&self, py: Python<'_>) -> PyResult<Py<PyTuple>> {
        py_util::once_try_init(&self.init_sql_cache, || {
            py_util::tuple_from_values(
                py,
                self.inputs()
                    .init_sql
                    .iter()
                    .map(|s| PyString::from_bytes(py, s.as_bytes()).map(Bound::into_any)),
            )
            .map(Bound::unbind)
        })
        .map(|v| v.clone_ref(py))
    }
    #[getter]
    fn multi_statements(&self) -> bool {
        self.inputs().multi_statements
    }
    #[getter]
    fn local_infile(&self) -> bool {
        self.inputs().local_infile
    }
    #[getter]
    fn autocommit(&self) -> bool {
        self.inputs().autocommit
    }
    #[getter]
    fn connect_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.inputs().timeouts.connect)
    }
    #[getter]
    fn read_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.inputs().timeouts.read)
    }
    #[getter]
    fn write_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.inputs().timeouts.write)
    }
    #[getter]
    fn operation_timeout<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        config::timeout_object(py, self.inputs().timeouts.operation)
    }
    /// TCP idle seconds before probing, or None for Unix or disabled probes.
    #[getter]
    fn tcp_keepalive<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyInt>>> {
        self.inputs()
            .endpoint
            .tcp_keepalive()
            .map(|n| py_util::int_u64(py, n.into()))
            .transpose()
    }
    #[getter]
    fn net_read_timeout<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyInt>>> {
        self.server_timeout(py, 0)
    }
    #[getter]
    fn net_write_timeout<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyInt>>> {
        self.server_timeout(py, 1)
    }
    #[getter]
    fn wait_timeout<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyInt>>> {
        self.server_timeout(py, 2)
    }
    #[getter]
    fn innodb_lock_wait_timeout<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Option<Bound<'py, PyInt>>> {
        self.server_timeout(py, 3)
    }
    #[getter]
    fn decode_json(&self) -> bool {
        self.inputs().decode.decode_json
    }
    #[getter]
    fn decode_geometry(&self) -> bool {
        self.inputs().decode.decode_geometry
    }
    #[getter]
    fn decode_vector(&self) -> bool {
        self.inputs().decode.decode_vector
    }
    #[getter]
    fn decode_set(&self) -> bool {
        self.inputs().decode.decode_set
    }
    #[getter]
    fn decode_bit(&self) -> bool {
        self.inputs().decode.decode_bit
    }
    #[getter]
    fn use_decimal(&self) -> bool {
        self.inputs().decode.use_decimal
    }
    #[getter]
    fn use_timedelta(&self) -> bool {
        self.inputs().decode.use_timedelta
    }
    #[getter]
    fn decode_text_strict(&self) -> bool {
        self.inputs().decode.decode_text_strict
    }
    #[getter]
    fn decode_date_strict(&self) -> bool {
        self.inputs().decode.decode_date_strict
    }
    #[getter]
    fn max_allowed_packet<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyInt>> {
        py_util::int_usize(py, self.inputs().limits.max_allowed_packet)
    }
    #[getter]
    fn max_received_packet<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyInt>> {
        py_util::int_usize(py, self.inputs().limits.max_received_packet)
    }
    #[getter]
    fn result_memory_limit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyInt>> {
        py_util::int_usize(py, self.inputs().limits.result_memory_limit)
    }
    #[getter]
    fn total_result_memory_limit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyInt>> {
        py_util::int_usize(py, self.inputs().limits.total_result_memory_limit)
    }
    /// Maximum SQL entries per physical connection. Zero disables caching.
    #[getter]
    fn statement_cache_size<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyInt>> {
        py_util::int_usize(py, usize::from(self.inputs().limits.statement_cache_size))
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<Py<PyString>> {
        py_util::once_try_init(&self.repr_cache, || {
            let summary = errors::message(
                py,
                format_args!(
                    "ConnectOptions(has_password={}, has_server_public_key={})",
                    if self.has_password() { "True" } else { "False" },
                    if self.has_server_public_key() {
                        "True"
                    } else {
                        "False"
                    }
                ),
            )?;
            PyString::from_bytes(py, summary.as_bytes()).map(Bound::unbind)
        })
        .map(|v| v.clone_ref(py))
    }
    fn __str__(&self, py: Python<'_>) -> PyResult<Py<PyString>> {
        self.__repr__(py)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_uses_python_booleans_and_redacts_password() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let class = py.get_type::<ConnectOptions>();
            let options = class.call_method1("from_url", ("mysql://u:secret@host",))?;
            let expected = "ConnectOptions(has_password=True, has_server_public_key=False)";
            assert_eq!(options.repr()?.to_str()?, expected);
            assert_eq!(options.str()?.to_str()?, expected);
            Ok(())
        })
    }

    #[test]
    fn keyword_signatures_follow_registry() {
        Python::initialize();
        Python::attach(|py| {
            let class = py.get_type::<ConnectOptions>();
            let from_url = class.getattr("from_url").unwrap();
            let signature = from_url.getattr("__text_signature__").unwrap();
            assert_eq!(
                signature.cast::<PyString>().unwrap().to_str().unwrap(),
                "($cls, url)"
            );
            let module = PyModule::new(py, "_sqlaero").unwrap();
            let connect = wrap_pyfunction!(crate::connection::connect, &module).unwrap();
            for callable in [
                class.clone().into_any(),
                class.getattr("replace").unwrap(),
                class.getattr("__replace__").unwrap(),
                connect.into_any(),
            ] {
                let text = callable.getattr("__text_signature__").unwrap();
                let signature = text.cast::<PyString>().unwrap().to_str().unwrap();
                let (_, args) = signature.split_once("*, ").unwrap();
                let names: Vec<_> = args
                    .trim_end_matches(')')
                    .split(',')
                    .map(|p| p.trim().split('=').next().unwrap())
                    .collect();
                assert_eq!(names, CANONICAL_PARAM_NAMES);
            }
        });
    }
}
