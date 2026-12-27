//! Shared establishment steps with synchronous and Tokio drivers.

#![deny(unsafe_code)]

use crate::memory::Buffer;
use crate::protocol::auth::{self, AuthError, AuthPath, AuthResponse, CachingSha2};
use crate::protocol::framing::{MAX_MESSAGE_PAYLOAD, MessageReader, MessageWriter, WireError};
use crate::protocol::packets;
use crate::transport::asynchronous::{AsyncBlockingGate, CancelGate, Parked};
use crate::transport::channel::{Channel, ChannelError, ControlStep};
use crate::transport::compression::{Negotiated, Options as CompressionOptions};
use crate::transport::deadline::{Direction, IoBudget, TimeoutKind};
use crate::transport::socket::{Transport, WaitStatus};
use crate::transport::tls::materials::{self, MATERIAL_LIMIT, MaterialReadError};
use mysql_common::constants::{CapabilityFlags, StatusFlags};
use mysql_common::packets::{AuthPlugin, HandshakeResponse, SslRequest};
use mysql_common::proto::MySerialize;
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use std::collections::VecDeque;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

/// An explicitly selected native endpoint; Unix never falls back to TCP.
#[derive(Debug)]
pub enum Endpoint {
    /// Resolve the original host for dialing; TLS identity remains separate.
    Tcp {
        /// Original host, without SQL quoting or normalization.
        host: String,
        /// TCP port already validated at the binding boundary.
        port: u16,
        /// Idle seconds before the first probe, or None to disable keepalive.
        keepalive: Option<u16>,
    },
    /// A normalized, lossless native path.
    Unix(PathBuf),
}

impl Endpoint {
    /// Return the configured TCP idle time, absent for Unix or disabled probes.
    pub fn tcp_keepalive(&self) -> Option<u16> {
        match self {
            Self::Tcp { keepalive, .. } => *keepalive,
            Self::Unix(_) => None,
        }
    }

    /// Copy the original host or native path without normalizing it.
    ///
    /// # Errors
    /// Returns a reservation failure before copying.
    pub fn try_clone(&self) -> Result<Self, std::collections::TryReserveError> {
        match self {
            Self::Tcp {
                host,
                port,
                keepalive,
            } => {
                let mut copy = String::new();
                copy.try_reserve_exact(host.len())?;
                copy.push_str(host);
                Ok(Self::Tcp {
                    host: copy,
                    port: *port,
                    keepalive: *keepalive,
                })
            }
            Self::Unix(path) => {
                let mut copy = PathBuf::new();
                copy.try_reserve_exact(path.as_os_str().len())?;
                copy.push(path);
                Ok(Self::Unix(copy))
            }
        }
    }
}

/// A reusable, parsed RSA key for full authentication.
#[derive(Clone)]
pub struct PreparedServerKey(Arc<aws_lc_rs::rsa::OaepPublicEncryptingKey>);

/// Read and validate a pinned server key once.
///
/// # Errors
/// Preserves the original file path or key parsing error.
pub fn prepare_server_key(source: PublicKeySource) -> Result<PreparedServerKey, ConnectError> {
    let (bytes, path) = match source {
        PublicKeySource::Path(path) => match materials::regular_file(&path, MATERIAL_LIMIT) {
            Ok(bytes) => (bytes, Some(path)),
            Err(source) => {
                return Err(ConnectError::PublicKey {
                    path: Some(path),
                    source,
                });
            }
        },
        PublicKeySource::Pem(bytes) => (bytes, None),
    };
    if bytes.len() > MATERIAL_LIMIT {
        return Err(ConnectError::PublicKey {
            path,
            source: MaterialReadError::Limit,
        });
    }
    auth::server_key(&bytes)
        .map(PreparedServerKey)
        .map_err(|_| ConnectError::PublicKey {
            path,
            source: MaterialReadError::Invalid,
        })
}

/// Prepared TLS configuration and an already validated expected identity.
pub struct ConnectTls {
    /// Normalized allowed lower bound retained for failure diagnostics.
    pub minimum: crate::transport::tls::Version,
    /// Additional allowed upper bound, not an inferred peer capability.
    pub maximum: Option<crate::transport::tls::Version>,
    /// Immutable provider, verifier and optional client signing identity.
    pub config: Arc<ClientConfig>,
    /// Expected DNS/IP identity or the non-SNI internal name for unnamed Unix.
    pub name: ServerName<'static>,
}

/// One explicitly trusted RSA SPKI source, prepared before any connection.
pub enum PublicKeySource {
    /// A native lossless filesystem path.
    Path(PathBuf),
    /// Immutable owned SPKI PEM bytes; never an automatically fetched key.
    Pem(Vec<u8>),
}

/// Establishment-only inputs. Python objects and callbacks are not permitted.
/// This internal Rust API receives a resolved TLS policy, not Python defaults.
pub struct ConnectParams {
    /// Exactly one selected endpoint.
    pub endpoint: Endpoint,
    /// User text, strictly UTF-8 in the fixed utf8mb4 handshake context.
    pub user: String,
    /// UTF-8 password storage, erased as soon as authentication no longer needs it.
    pub password: Zeroizing<Vec<u8>>,
    /// Optional initial database, selected in the authentication response.
    pub database: Option<String>,
    /// Explicit compression permissions; Default permits raw transport only.
    pub compression: CompressionOptions,
    /// Whether one text command may contain several SQL statements.
    pub multi_statements: bool,
    /// Enable client LOCAL capability, without authorizing any particular file.
    pub local_infile: bool,
    /// Explicitly resolved TLS policy; None means no TLS on this internal path.
    pub tls: Option<ConnectTls>,
    /// Optional trusted local RSA SPKI public-key file, validated even if unused.
    pub server_public_key: Option<PublicKeySource>,
    /// Original establishment budget, shared with later session initialization.
    pub connect_timeout: Option<Duration>,
    /// Maximum continuous read wait without actual progress.
    pub read_timeout: Option<Duration>,
    /// Maximum continuous write wait without actual progress.
    pub write_timeout: Option<Duration>,
    /// Client logical-send limit, including command bytes when present.
    pub max_send: usize,
    /// Client logical-receive limit, excluding physical frame headers.
    pub max_receive: usize,
}

/// Metadata actually received from the greeting and final authentication OK.
#[derive(Debug)]
pub struct ServerMetadata {
    /// Real protocol-reported server version text.
    pub version: String,
    /// Parsed target version used only for supported-line checks.
    pub version_tuple: (u16, u16, u16),
    /// Server connection identifier.
    pub connection_id: u32,
    /// Status flags from the latest complete authentication confirmation.
    pub status: StatusFlags,
    /// Direct, fast or full authentication actually observed on the wire.
    pub auth_path: AuthPath,
}

/// Establishment failure with no automatic retry or security downgrade.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// An invalid native configuration, before opening a socket where possible.
    #[error("invalid connection configuration: {0}")]
    Configuration(&'static str),
    /// A host resolution or other unclassified preparation operation failed.
    #[error("connection preparation failed: {0}")]
    Preparation(#[from] std::io::Error),
    /// Local trusted public-key preparation failed before authentication.
    #[error("server_public_key: {source}")]
    PublicKey {
        /// Actual file source, absent for inline PEM.
        path: Option<PathBuf>,
        /// Failure classified before opening a connection.
        #[source]
        source: MaterialReadError,
    },
    /// The server did not provide the required modern MySQL protocol.
    #[error("unsupported MySQL server or capability: {0}")]
    Unsupported(&'static str),
    /// A complete packet was malformed.
    #[error(transparent)]
    Wire(#[from] WireError),
    /// A real transport, TLS or timeout failure occurred.
    #[error(transparent)]
    Channel(#[from] ChannelError),
    /// The actual TLS phase failed, retaining configured bounds and cause.
    #[error("TLS handshake failed; allowed TLS range: {}..{}; native cause: {source}",
        .minimum.as_str(), .maximum.map_or("None (no extra maximum)", crate::transport::tls::Version::as_str))]
    TlsHandshake {
        /// Configured lower bound.
        minimum: crate::transport::tls::Version,
        /// Configured extra upper bound, if any.
        maximum: Option<crate::transport::tls::Version>,
        /// Original channel error; no version rejection is inferred.
        #[source]
        source: ChannelError,
    },
    /// The actual authentication result failed.
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// The original establishment deadline expired during preparation.
    #[error(transparent)]
    Timeout(#[from] TimeoutKind),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Socket,
    Greeting,
    SslRequest,
    Tls,
    Login,
    Authentication,
    Reply,
    Finished,
    Failed,
}

struct Outgoing {
    bytes: Zeroizing<Vec<u8>>,
    framing: MessageWriter,
}

/// A successfully authenticated transport. It is deliberately not a Ready
/// SQLAero session: initialization must consume the same original budget.
pub struct Authenticated {
    /// The same endpoint, TLS state and packet-sequence context.
    pub channel: Channel,
    /// Actual negotiated capabilities.
    pub capabilities: CapabilityFlags,
    /// Confirmed server metadata.
    pub metadata: ServerMetadata,
    /// Remaining original establishment budget, never reset after login.
    pub budget: IoBudget,
    /// Effective client send limit, before the server's value is read.
    pub max_send: usize,
    /// Effective client receive limit.
    pub max_receive: usize,
}

/// One concrete connect continuation. Only real TCP address attempts and the
/// protocol's own steps are represented; there is no general action engine.
pub struct Establish {
    params: ConnectParams,
    budget: Option<IoBudget>,
    addresses: VecDeque<SocketAddr>,
    channel: Option<Channel>,
    parked: Option<Parked>,
    phase: Phase,
    incoming: MessageReader,
    outgoing: Option<Outgoing>,
    auth: Option<CachingSha2>,
    key: Option<Arc<aws_lc_rs::rsa::OaepPublicEncryptingKey>>,
    metadata: Option<ServerMetadata>,
    capabilities: CapabilityFlags,
    compression: Option<Negotiated>,
    nonce: [u8; 20],
}

impl Establish {
    /// Validate native fields, fix the original deadline, prepare explicit
    /// trust material and resolve TCP addresses once. System DNS may block;
    /// its elapsed time is included and checked immediately on return.
    ///
    /// # Errors
    /// Returns invalid configuration, file/key, DNS or elapsed-budget failures.
    pub fn new(params: ConnectParams) -> Result<Self, ConnectError> {
        let budget = IoBudget::new(
            TimeoutKind::Connect,
            params.connect_timeout,
            params.read_timeout,
            params.write_timeout,
        );
        Self::with_budget(params, budget)
    }

    /// Continue with the original boundary-owned establishment deadline, so
    /// configuration/TLS preparation is not granted a second timeout window.
    ///
    /// # Errors
    /// Returns the same validation/preparation failures as [`Self::new`].
    pub fn with_budget(params: ConnectParams, budget: IoBudget) -> Result<Self, ConnectError> {
        Self::start(params, budget, None)
    }

    /// Use an already parsed key without reopening its source.
    ///
    /// # Errors
    /// Rejects raw sources and reports the same setup errors as [`Self::with_budget`].
    pub fn with_prepared_key(
        params: ConnectParams,
        budget: IoBudget,
        key: Option<PreparedServerKey>,
    ) -> Result<Self, ConnectError> {
        if params.server_public_key.is_some() {
            return Err(ConnectError::Configuration(
                "prepared connection cannot include a raw key source",
            ));
        }
        Self::start(params, budget, key)
    }

    fn start(
        mut params: ConnectParams,
        budget: IoBudget,
        prepared: Option<PreparedServerKey>,
    ) -> Result<Self, ConnectError> {
        Self::validate(&params)?;
        let key = params
            .server_public_key
            .take()
            .map(prepare_server_key)
            .transpose()?
            .or(prepared);
        let addresses = match &params.endpoint {
            Endpoint::Tcp { host, port, .. } => (host.as_str(), *port).to_socket_addrs()?.collect(),
            Endpoint::Unix(_) => VecDeque::new(),
        };
        Self::prepared(params, budget, key, addresses)
    }

    fn validate(params: &ConnectParams) -> Result<(), ConnectError> {
        if params.user.is_empty()
            || params.user.contains('\0')
            || params.password.contains(&0)
            || params
                .database
                .as_ref()
                .is_some_and(|name| name.is_empty() || name.contains('\0'))
        {
            return Err(ConnectError::Configuration(
                "user/database must be nonempty when provided; identity fields cannot contain NUL",
            ));
        }
        if params.max_send == 0
            || params.max_receive == 0
            || params.max_send > MAX_MESSAGE_PAYLOAD
            || params.max_receive > MAX_MESSAGE_PAYLOAD
        {
            return Err(ConnectError::Configuration(
                "logical message limits must be within 1..=1GiB",
            ));
        }
        Ok(())
    }

    /// Prepare keys, resolve DNS and dial without blocking the reactor.
    /// # Errors
    /// Reports validation, cancellation, socket and original budget failures.
    pub fn new_async(
        params: ConnectParams,
        budget: IoBudget,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> impl Future<Output = Result<Self, ConnectError>> {
        Self::new_async_with_key(params, budget, None, gate, cancel)
    }

    /// Dial using a frozen key or a deferred source, never both.
    /// # Errors
    /// Reports conflicting sources and the same failures as [Self::new_async].
    pub fn new_async_with_key(
        mut params: ConnectParams,
        mut budget: IoBudget,
        prepared: Option<PreparedServerKey>,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> impl Future<Output = Result<Self, ConnectError>> {
        let guard = cancel.guard();
        async move {
            let guard = guard;
            Self::validate(&params)?;
            let key = if let Some(key) = prepared {
                if params.server_public_key.is_some() {
                    return Err(ConnectError::Configuration(
                        "prepared connection cannot include a raw key source",
                    ));
                }
                Some(key)
            } else if let Some(source) = params.server_public_key.take() {
                Some(
                    gate.run(false, &mut budget, cancel, move || {
                        prepare_server_key(source)
                    })
                    .await
                    .map_err(ChannelError::from)??,
                )
            } else {
                None
            };
            let (mut transport, local) = match &mut params.endpoint {
                Endpoint::Tcp {
                    host,
                    port,
                    keepalive,
                } => {
                    let host = super::state::try_owned_str(host)?;
                    let port = *port;
                    let mut addresses = gate
                        .run(false, &mut budget, cancel, move || {
                            let mut resolved = VecDeque::new();
                            for address in (host.as_str(), port).to_socket_addrs()? {
                                resolved.try_reserve(1).map_err(WireError::from)?;
                                resolved.push_back(address);
                            }
                            Ok::<_, ConnectError>(resolved)
                        })
                        .await
                        .map_err(ChannelError::from)??;
                    loop {
                        let address = addresses.pop_front().ok_or(ConnectError::Configuration(
                            "host resolved to no usable address",
                        ))?;
                        match cancel
                            .dial(&mut budget, Transport::tcp_async(address, *keepalive))
                            .await
                            .map_err(ChannelError::from)?
                        {
                            Ok(t) => break (t, false),
                            Err(_) if !addresses.is_empty() => continue,
                            Err(e) => return Err(ChannelError::from(e).into()),
                        }
                    }
                }
                #[cfg(unix)]
                Endpoint::Unix(path) => {
                    let path = std::mem::take(path);
                    (
                        cancel
                            .dial(
                                &mut budget,
                                async move { Transport::unix_async(&path).await },
                            )
                            .await
                            .map_err(ChannelError::from)?
                            .map_err(ChannelError::from)?,
                        true,
                    )
                }
                #[cfg(not(unix))]
                Endpoint::Unix(_) => {
                    return Err(ConnectError::Unsupported(
                        "unix_socket is not supported on this platform",
                    ));
                }
            };
            budget.progress(Direction::Write);
            let mut job = Self::prepared(params, budget, key, VecDeque::new())?;
            job.parked = Some(cancel.park(&mut transport).map_err(ChannelError::from)?);
            job.channel = Some(Channel::new(transport, local));
            job.phase = Phase::Greeting;
            guard.handoff();
            Ok(job)
        }
    }

    /// Drive authentication and TLS flights on an asynchronously dialed socket.
    /// # Errors
    /// Preserves authentication, handshake and transport errors.
    pub async fn advance_async(
        self,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> Result<Authenticated, ConnectError> {
        let mut guard = cancel.guard();
        let authenticated = self.authenticate_async(gate, cancel).await?;
        guard.finish().map_err(ChannelError::from)?;
        Ok(authenticated)
    }

    pub(super) async fn authenticate_async(
        mut self,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> Result<Authenticated, ConnectError> {
        if let Some(parked) = self.parked.take() {
            let channel = self
                .channel
                .as_mut()
                .ok_or(ConnectError::Configuration("missing channel"))?;
            channel.transport = parked.reclaim(cancel).map_err(ChannelError::from)?;
        }
        loop {
            cancel.check().map_err(ChannelError::from)?;
            if !self
                .channel
                .as_ref()
                .is_some_and(|c| c.transport.is_async())
            {
                return Err(ConnectError::Configuration("expected asynchronous channel"));
            }
            if let ControlStep::Ready(ready) = self.advance()? {
                return Ok(ready);
            }
            let channel = self
                .channel
                .as_mut()
                .ok_or(ConnectError::Configuration("missing channel"))?;
            let budget = self
                .budget
                .as_mut()
                .ok_or(ConnectError::Configuration("missing budget"))?;
            if let Err(source) = channel.resume_async(budget, gate, cancel).await {
                if self.phase == Phase::Tls
                    && let Some(tls) = &self.params.tls
                {
                    return Err(ConnectError::TlsHandshake {
                        minimum: tls.minimum,
                        maximum: tls.maximum,
                        source,
                    });
                }
                return Err(source.into());
            }
        }
    }

    fn prepared(
        params: ConnectParams,
        budget: IoBudget,
        key: Option<PreparedServerKey>,
        addresses: VecDeque<SocketAddr>,
    ) -> Result<Self, ConnectError> {
        let key = key.map(|k| k.0);
        budget.check()?;
        Ok(Self {
            incoming: MessageReader::new(params.max_receive),
            params,
            budget: Some(budget),
            addresses,
            channel: None,
            parked: None,
            phase: Phase::Socket,
            outgoing: None,
            auth: None,
            key,
            metadata: None,
            capabilities: CapabilityFlags::empty(),
            compression: None,
            nonce: [0; 20],
        })
    }

    /// Advance native establishment until complete or a host control boundary.
    /// The binding releases the GIL for this call and checks signals on Control.
    ///
    /// # Errors
    /// Returns a real establishment failure. Controlled secrets and transport
    /// are released immediately on failure; no alternate TLS policy is tried.
    pub fn advance(&mut self) -> Result<ControlStep<Authenticated>, ConnectError> {
        let result = self.advance_inner();
        if result.is_err() {
            self.params.password.zeroize();
            self.auth = None;
            self.outgoing = None;
            self.channel = None;
            self.phase = Phase::Failed;
        }
        result
    }

    fn advance_inner(&mut self) -> Result<ControlStep<Authenticated>, ConnectError> {
        loop {
            self.budget
                .as_ref()
                .ok_or(ConnectError::Configuration(
                    "establishment already consumed",
                ))?
                .check()?;
            let step = match self.phase {
                Phase::Socket => self.advance_socket()?,
                Phase::Tls => self.advance_tls()?,
                Phase::SslRequest | Phase::Login | Phase::Reply => self.send_authentication()?,
                Phase::Greeting | Phase::Authentication => {
                    let data = match self.receive_authentication()? {
                        ControlStep::Ready(data) => data,
                        ControlStep::Control => return Ok(ControlStep::Control),
                    };
                    if self.phase == Phase::Greeting {
                        self.accept_greeting(&data)?;
                    } else if let Some(ready) = self.accept_authentication(&data)? {
                        return Ok(ControlStep::Ready(ready));
                    }
                    continue;
                }
                _ => return Err(ConnectError::Configuration("establishment already ended")),
            };
            if matches!(step, ControlStep::Control) {
                return Ok(ControlStep::Control);
            }
        }
    }

    fn advance_socket(&mut self) -> Result<ControlStep<()>, ConnectError> {
        let budget = self.budget.as_mut().ok_or(ConnectError::Configuration(
            "establishment already consumed",
        ))?;
        if self.channel.is_none() {
            let transport = match &self.params.endpoint {
                #[cfg(unix)]
                Endpoint::Unix(path) => Transport::unix(path),
                #[cfg(not(unix))]
                Endpoint::Unix(_) => {
                    return Err(ConnectError::Unsupported(
                        "unix_socket is not supported on this platform; use host and port for TCP",
                    ));
                }
                Endpoint::Tcp { keepalive, .. } => {
                    let address = self
                        .addresses
                        .pop_front()
                        .ok_or(ConnectError::Configuration(
                            "host resolved to no usable address",
                        ))?;
                    match Transport::tcp_with_keepalive(address, *keepalive) {
                        Ok(transport) => Ok(transport),
                        Err(_) if !self.addresses.is_empty() => return Ok(ControlStep::Ready(())),
                        Err(error) => Err(error),
                    }
                }
            }
            .map_err(ChannelError::from)?;
            self.channel = Some(Channel::new(
                transport,
                matches!(self.params.endpoint, Endpoint::Unix(_)),
            ));
        }
        let channel = self
            .channel
            .as_mut()
            .ok_or(ConnectError::Configuration("missing endpoint"))?;
        match channel.connected() {
            Ok(true) => self.phase = Phase::Greeting,
            Ok(false) => {
                if channel.wait(Direction::Write, budget)? == WaitStatus::Control {
                    return Ok(ControlStep::Control);
                }
            }
            Err(_) if !self.addresses.is_empty() => self.channel = None,
            Err(error) => return Err(error.into()),
        }
        Ok(ControlStep::Ready(()))
    }

    fn advance_tls(&mut self) -> Result<ControlStep<()>, ConnectError> {
        let budget = self.budget.as_mut().ok_or(ConnectError::Configuration(
            "establishment already consumed",
        ))?;
        let channel = self
            .channel
            .as_mut()
            .ok_or(ConnectError::Configuration("missing channel"))?;
        let tls = self
            .params
            .tls
            .as_ref()
            .ok_or(ConnectError::Configuration("missing TLS configuration"))?;
        let minimum = tls.minimum;
        let maximum = tls.maximum;
        let failure = |source| ConnectError::TlsHandshake {
            minimum,
            maximum,
            source,
        };
        match channel
            .until_control(budget, Channel::handshake_step)
            .map_err(failure)?
        {
            ControlStep::Ready(()) => {
                self.phase = Phase::Login;
                self.prepare_login()?;
            }
            ControlStep::Control => return Ok(ControlStep::Control),
        }
        Ok(ControlStep::Ready(()))
    }

    fn send_authentication(&mut self) -> Result<ControlStep<()>, ConnectError> {
        let budget = self.budget.as_mut().ok_or(ConnectError::Configuration(
            "establishment already consumed",
        ))?;
        let channel = self
            .channel
            .as_mut()
            .ok_or(ConnectError::Configuration("missing channel"))?;
        let outgoing = self.outgoing.as_mut().ok_or(ConnectError::Configuration(
            "missing authentication response",
        ))?;
        match channel.send_until_control(&mut outgoing.framing, &outgoing.bytes, budget, None)? {
            ControlStep::Ready(()) => {
                self.outgoing = None;
                if self.phase == Phase::SslRequest {
                    let tls = self
                        .params
                        .tls
                        .as_ref()
                        .ok_or(ConnectError::Configuration("missing TLS configuration"))?;
                    channel.start_tls(Arc::clone(&tls.config), tls.name.clone())?;
                    self.phase = Phase::Tls;
                } else {
                    self.phase = Phase::Authentication;
                }
            }
            ControlStep::Control => return Ok(ControlStep::Control),
        }
        Ok(ControlStep::Ready(()))
    }

    fn receive_authentication(&mut self) -> Result<ControlStep<Buffer<u8>>, ConnectError> {
        let budget = self.budget.as_mut().ok_or(ConnectError::Configuration(
            "establishment already consumed",
        ))?;
        let channel = self
            .channel
            .as_mut()
            .ok_or(ConnectError::Configuration("missing channel"))?;
        match channel.receive_until_control(&mut self.incoming, budget, None)? {
            ControlStep::Ready(data) => {
                self.incoming = MessageReader::new(self.params.max_receive);
                Ok(ControlStep::Ready(data))
            }
            ControlStep::Control => Ok(ControlStep::Control),
        }
    }

    fn accept_greeting(&mut self, data: &[u8]) -> Result<(), ConnectError> {
        if data.first() == Some(&0xff) {
            return Err(AuthError::Server(
                packets::server_error(data, CapabilityFlags::empty())?.into_owned(),
            )
            .into());
        }
        let greeting = packets::handshake(data)?;
        let version = greeting
            .server_version_parsed()
            .ok_or(ConnectError::Unsupported("unrecognized version"))?;
        if !matches!((version.0, version.1), (8, 4) | (9, 7)) {
            return Err(ConnectError::Unsupported("expected MySQL 8.4 or 9.7"));
        }
        self.metadata = Some(ServerMetadata {
            version: super::state::try_owned_str(
                std::str::from_utf8(greeting.server_version_ref())
                    .map_err(|_| WireError::Malformed("invalid server version text"))?,
            )?,
            version_tuple: version,
            connection_id: greeting.connection_id(),
            status: greeting.status_flags(),
            auth_path: AuthPath::Direct,
        });
        self.nonce = greeting
            .nonce()
            .try_into()
            .map_err(|_| WireError::Malformed("invalid greeting nonce"))?;
        // The greeting name is a hint, not this account's final
        // authentication requirement. Declare our supported plugin in
        // login and judge any subsequent AuthSwitch independently.
        greeting
            .auth_plugin_name_ref()
            .filter(|name| !name.is_empty())
            .ok_or(ConnectError::Unsupported("authentication plugin missing"))?;
        let required = CapabilityFlags::CLIENT_PROTOCOL_41
            | CapabilityFlags::CLIENT_SECURE_CONNECTION
            | CapabilityFlags::CLIENT_PLUGIN_AUTH
            | CapabilityFlags::CLIENT_SESSION_TRACK;
        if !greeting.capabilities().contains(required) {
            return Err(ConnectError::Unsupported(
                "required protocol-41/auth/session-track capabilities missing",
            ));
        }
        self.capabilities = required
            | ((CapabilityFlags::CLIENT_LONG_PASSWORD
                | CapabilityFlags::CLIENT_LONG_FLAG
                | CapabilityFlags::CLIENT_TRANSACTIONS
                | CapabilityFlags::CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA
                | CapabilityFlags::CLIENT_DEPRECATE_EOF
                | CapabilityFlags::CLIENT_MULTI_RESULTS
                | CapabilityFlags::CLIENT_PS_MULTI_RESULTS)
                & greeting.capabilities());
        let compression = self
            .params
            .compression
            .negotiate(greeting.capabilities())
            .map_err(ConnectError::Configuration)?;
        self.capabilities |= compression.capabilities;
        self.compression = Some(compression);
        if self.params.local_infile {
            if !greeting
                .capabilities()
                .contains(CapabilityFlags::CLIENT_LOCAL_FILES)
            {
                return Err(ConnectError::Unsupported(
                    "server does not support requested local_infile",
                ));
            }
            self.capabilities
                .insert(CapabilityFlags::CLIENT_LOCAL_FILES);
        }
        if self.params.multi_statements {
            if !greeting
                .capabilities()
                .contains(CapabilityFlags::CLIENT_MULTI_STATEMENTS)
            {
                return Err(ConnectError::Unsupported(
                    "server does not support requested multi_statements",
                ));
            }
            self.capabilities
                .insert(CapabilityFlags::CLIENT_MULTI_STATEMENTS);
        }
        if self.params.database.is_some() {
            self.capabilities
                .insert(CapabilityFlags::CLIENT_CONNECT_WITH_DB);
        }
        if self.params.tls.is_some() {
            if !greeting
                .capabilities()
                .contains(CapabilityFlags::CLIENT_SSL)
            {
                return Err(ConnectError::Unsupported(
                    "server does not support required TLS",
                ));
            }
            self.capabilities.insert(CapabilityFlags::CLIENT_SSL);
            let request = SslRequest::new(self.capabilities, self.params.max_receive as u32, 45);
            let mut bytes = Zeroizing::new(Vec::new());
            bytes.try_reserve_exact(32).map_err(WireError::Allocation)?;
            request.serialize(&mut bytes);
            self.outgoing = Some(Outgoing {
                framing: MessageWriter::new(bytes.len(), self.params.max_send)?,
                bytes,
            });
            self.phase = Phase::SslRequest;
        } else {
            self.phase = Phase::Login;
            self.prepare_login()?;
        }
        Ok(())
    }

    fn accept_authentication(
        &mut self,
        data: &[u8],
    ) -> Result<Option<Authenticated>, ConnectError> {
        let auth = self
            .auth
            .as_mut()
            .ok_or(ConnectError::Configuration("missing authentication state"))?;
        match auth.advance(data)? {
            AuthResponse::AwaitConfirmation => (),
            AuthResponse::Reply(bytes) => {
                self.outgoing = Some(Outgoing {
                    framing: MessageWriter::new(bytes.len(), self.params.max_send)?,
                    bytes,
                });
                self.phase = Phase::Reply;
            }
            AuthResponse::Complete(ok) => {
                let path = auth.path();
                self.auth = None;
                let mut metadata = self
                    .metadata
                    .take()
                    .ok_or(ConnectError::Configuration("missing server metadata"))?;
                metadata.status = ok.status_flags();
                metadata.auth_path = path;
                let compression = self.compression.ok_or(ConnectError::Configuration(
                    "missing negotiated compression",
                ))?;
                if let Some(algorithm) = compression.algorithm {
                    self.channel
                        .as_mut()
                        .ok_or(ConnectError::Configuration("missing channel"))?
                        .enable_compression(algorithm, compression.zstd_level)?;
                }
                self.phase = Phase::Finished;
                return Ok(Some(Authenticated {
                    channel: self
                        .channel
                        .take()
                        .ok_or(ConnectError::Configuration("missing channel"))?,
                    capabilities: self.capabilities,
                    metadata,
                    budget: self
                        .budget
                        .take()
                        .ok_or(ConnectError::Configuration("missing original budget"))?,
                    max_send: self.params.max_send,
                    max_receive: self.params.max_receive,
                }));
            }
        }
        Ok(None)
    }

    fn prepare_login(&mut self) -> Result<(), ConnectError> {
        let secure = self.channel.as_ref().is_some_and(Channel::secure);
        let auth = CachingSha2::new(
            b"caching_sha2_password",
            std::mem::take(&mut self.params.password),
            self.nonce,
            secure,
            self.key.clone(),
            self.capabilities,
            self.params.max_send,
        )?;
        let token = auth.initial_response();
        let metadata = self
            .metadata
            .as_ref()
            .ok_or(ConnectError::Configuration("missing greeting"))?;
        // Both negotiated auth encodings use one length byte for a 0/32-byte
        // token. Account for every real field, rather than rejecting on an
        // inflated allocation estimate or a historical statement-size limit.
        let lengths = [
            32,
            self.params.user.len(),
            1,
            token.len(),
            1,
            self.params.database.as_ref().map_or(0, String::len),
            usize::from(self.params.database.is_some()),
            b"caching_sha2_password".len(),
            1,
            usize::from(
                self.capabilities
                    .contains(CapabilityFlags::CLIENT_ZSTD_COMPRESSION_ALGORITHM),
            ),
        ];
        let length = lengths
            .into_iter()
            .try_fold(0usize, usize::checked_add)
            .ok_or(WireError::Limit {
                required: usize::MAX,
                limit: self.params.max_send,
            })?;
        if length > self.params.max_send {
            return Err(WireError::Limit {
                required: length,
                limit: self.params.max_send,
            }
            .into());
        }
        let response = HandshakeResponse::new(
            Some(token.as_slice()),
            metadata.version_tuple,
            Some(self.params.user.as_bytes()),
            self.params.database.as_ref().map(|name| name.as_bytes()),
            Some(AuthPlugin::CachingSha2Password),
            self.capabilities,
            None,
            self.params.max_receive as u32,
        );
        let mut bytes = Zeroizing::new(Vec::new());
        bytes
            .try_reserve_exact(length)
            .map_err(WireError::Allocation)?;
        response.serialize(&mut bytes);
        // mysql_common 0.38.2 preserves the flag but does not serialize this
        // MySQL handshake suffix. Keep its parser/builder for all other fields.
        if self
            .capabilities
            .contains(CapabilityFlags::CLIENT_ZSTD_COMPRESSION_ALGORITHM)
        {
            bytes.push(
                self.compression
                    .ok_or(ConnectError::Configuration(
                        "missing negotiated compression level",
                    ))?
                    .zstd_level,
            );
        }
        debug_assert_eq!(bytes.len(), length);
        debug_assert_eq!(response.collation(), 45);
        debug_assert_eq!(response.capabilities(), self.capabilities);
        self.outgoing = Some(Outgoing {
            framing: MessageWriter::new(bytes.len(), self.params.max_send)?,
            bytes,
        });
        self.auth = Some(auth);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_key_preparation_preserves_source_errors() {
        let path = PathBuf::from(".");
        let original = path.as_os_str().as_encoded_bytes().as_ptr();
        assert!(matches!(
            prepare_server_key(PublicKeySource::Path(path)),
            Err(ConnectError::PublicKey { path: Some(path), source: MaterialReadError::Io(source) })
                if path.as_os_str().as_encoded_bytes().as_ptr() == original
                    && source.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert!(matches!(
            prepare_server_key(PublicKeySource::Pem(Vec::new())),
            Err(ConnectError::PublicKey {
                path: None,
                source: MaterialReadError::Invalid
            })
        ));
    }

    #[test]
    fn async_dial_reuses_prepared_key() -> Result<(), Box<dyn std::error::Error>> {
        use aws_lc_rs::rsa::{KeySize, OaepPublicEncryptingKey, PrivateDecryptingKey};
        let private =
            PrivateDecryptingKey::generate(KeySize::Rsa2048).map_err(|_| "test key generation")?;
        let key = PreparedServerKey(Arc::new(
            OaepPublicEncryptingKey::new(private.public_key())
                .map_err(|_| "test key preparation")?,
        ));
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let params = ConnectParams {
            endpoint: Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: listener.local_addr()?.port(),
                keepalive: None,
            },
            user: "test".into(),
            password: Default::default(),
            database: None,
            compression: Default::default(),
            multi_statements: false,
            local_infile: false,
            tls: None,
            server_public_key: None,
            connect_timeout: None,
            read_timeout: None,
            write_timeout: None,
            max_send: 65536,
            max_receive: 65536,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let gate = AsyncBlockingGate::new(1);
        let cancel = CancelGate::default();
        let budget = IoBudget::new(
            TimeoutKind::Connect,
            Some(Duration::from_secs(5)),
            None,
            None,
        );
        let job = runtime.block_on(Establish::new_async_with_key(
            params,
            budget,
            Some(key.clone()),
            &gate,
            &cancel,
        ))?;
        assert!(
            job.key
                .as_ref()
                .is_some_and(|stored| Arc::ptr_eq(stored, &key.0))
        );
        Ok(())
    }
}
