//! Immutable native configuration shared by connection attempts.

#![deny(unsafe_code)]

use crate::charset::Resolved;
use crate::result::decode;
use crate::session::connect::{Endpoint, PreparedServerKey};
use crate::session::initialize::ServerTimeout;
use crate::transport::compression::Options as CompressionOptions;
use crate::transport::deadline::{IoBudget, TimeoutKind};
use crate::transport::tls::{TlsEndpointError, TlsPolicy, TlsTarget};
use std::{fmt, sync::Arc, time::Duration};
use zeroize::Zeroizing;

/// Relative budgets. Each operation creates its own deadline.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClientTimeouts {
    /// Entire establishment.
    pub connect: Option<Duration>,
    /// Single read.
    pub read: Option<Duration>,
    /// Single write.
    pub write: Option<Duration>,
    /// Complete operation.
    pub operation: Option<Duration>,
}

impl ClientTimeouts {
    /// Start a fresh operation budget with the configured read and write limits.
    pub fn operation(&self) -> IoBudget {
        IoBudget::new(
            TimeoutKind::Operation,
            self.operation,
            self.read,
            self.write,
        )
    }
}

/// Validated byte limits.
#[derive(Clone, Copy, Debug)]
pub struct PacketAndMemoryLimits {
    /// Outgoing logical packet.
    pub max_allowed_packet: usize,
    /// Incoming logical packet.
    pub max_received_packet: usize,
    /// Single result.
    pub result_memory_limit: usize,
    /// All live results.
    pub total_result_memory_limit: usize,
    /// SQL entries retained per physical connection.
    pub statement_cache_size: u16,
}

impl PacketAndMemoryLimits {
    /// Largest supported number of cached statements per connection.
    pub const MAX_STATEMENT_CACHE_SIZE: u16 = 4096;
    /// Default number of cached statements per connection.
    pub const DEFAULT_STATEMENT_CACHE_SIZE: u16 = 64;
}

/// Invalid host syntax before DNS or TLS validation.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("host must be a DNS name or unbracketed IP, without URL, port, path, NUL or whitespace")]
pub struct HostError;

/// Check the native host boundary without applying DNS normalization.
///
/// # Errors
/// Rejects empty hosts, forbidden separators and malformed IPv6 literals.
pub fn validate_host(host: &str) -> Result<(), HostError> {
    if host.is_empty()
        || host.contains(['\0', '/', '\\', '[', ']'])
        || host.bytes().any(|byte| byte.is_ascii_whitespace())
        || (host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_err())
    {
        return Err(HostError);
    }
    Ok(())
}

/// Owned, normalized inputs consumed when freezing a configuration.
pub struct ConnectInputs {
    /// Login name.
    pub user: String,
    /// Absent and empty credentials remain distinct.
    pub password: Option<Arc<Zeroizing<Vec<u8>>>>,
    /// Dial target.
    pub endpoint: Endpoint,
    /// Initial database.
    pub database: Option<String>,
    /// Shared transport policy.
    pub tls_policy: Arc<TlsPolicy>,
    /// Pinned authentication key.
    pub server_public_key: Option<PreparedServerKey>,
    /// Explicit compression selection.
    pub compression: Option<CompressionOptions>,
    /// Permit multiple statements.
    pub multi_statements: bool,
    /// Permit local file requests.
    pub local_infile: bool,
    /// Resolved character set and collation.
    pub encoding: Resolved,
    /// Initial autocommit setting.
    pub autocommit: bool,
    /// Initial session SQL mode.
    pub sql_mode: Option<String>,
    /// Ordered initialization statements.
    pub init_sql: Arc<Vec<String>>,
    /// Relative client budgets.
    pub timeouts: ClientTimeouts,
    /// Session assignments in initialization order.
    pub server_timeouts: [Option<ServerTimeout>; 4],
    /// Result conversion defaults.
    pub decode: decode::Options,
    /// Per-packet and result budgets.
    pub limits: PacketAndMemoryLimits,
}

/// Frozen connection inputs and their matching peer identity.
pub struct ConnectConfig {
    inputs: ConnectInputs,
    tls_target: Option<TlsTarget>,
}

impl ConnectConfig {
    /// Bind normalized inputs to their TLS identity without I/O.
    ///
    /// # Errors
    /// Returns endpoint policy, identity or allocation errors.
    pub fn new(inputs: ConnectInputs) -> Result<Self, TlsEndpointError> {
        let tls_target = inputs.tls_policy.validate_endpoint(&inputs.endpoint)?;
        Ok(Self { inputs, tls_target })
    }
    /// Attach a prepared key without changing the validated peer identity.
    #[must_use]
    pub fn with_server_key(mut self, key: PreparedServerKey) -> Self {
        self.inputs.server_public_key = Some(key);
        self
    }

    /// Transfer the validated endpoint and its identity to a one-shot connection.
    #[must_use]
    pub fn into_parts(self) -> (ConnectInputs, Option<TlsTarget>) {
        (self.inputs, self.tls_target)
    }

    /// Borrow all normalized inputs without duplicating credentials.
    #[must_use]
    pub fn inputs(&self) -> &ConnectInputs {
        &self.inputs
    }
    /// Borrow the validated peer, if TLS is enabled.
    #[must_use]
    pub fn tls_target(&self) -> Option<&TlsTarget> {
        self.tls_target.as_ref()
    }
}

impl fmt::Debug for ConnectConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectConfig")
            .field("tls_enabled", &self.tls_target.is_some())
            .field(
                "has_server_public_key",
                &self.inputs.server_public_key.is_some(),
            )
            .field("limits", &self.inputs.limits)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::deadline::Direction;

    #[test]
    fn operation_uses_only_operation_and_directional_timeouts() {
        let mut timeouts = ClientTimeouts {
            connect: Some(Duration::ZERO),
            read: Some(Duration::ZERO),
            ..ClientTimeouts::default()
        };
        let mut budget = timeouts.operation();
        assert_eq!(
            budget.wait_duration(Direction::Read),
            Err(TimeoutKind::Read)
        );
        assert!(budget.wait_duration(Direction::Write).is_ok());

        timeouts.read = None;
        timeouts.write = Some(Duration::ZERO);
        let mut budget = timeouts.operation();
        assert!(budget.wait_duration(Direction::Read).is_ok());
        assert_eq!(
            budget.wait_duration(Direction::Write),
            Err(TimeoutKind::Write)
        );

        timeouts.operation = Some(Duration::ZERO);
        assert_eq!(timeouts.operation().check(), Err(TimeoutKind::Operation));
    }

    #[test]
    fn host_and_endpoint_boundaries() {
        for host in ["localhost", "127.0.0.1", "::1", "2001:db8::1", "db_name"] {
            validate_host(host).unwrap();
            let endpoint = Endpoint::Tcp {
                keepalive: Some(60),
                host: host.into(),
                port: u16::MAX,
            };
            assert!(
                matches!(endpoint.try_clone().unwrap(),Endpoint::Tcp{host:copy,port:u16::MAX,keepalive:Some(60)} if copy==host)
            );
        }
        for host in [
            "",
            "a\0b",
            "[::1]",
            "a/b",
            "a\\b",
            "a:33",
            "a b",
            "a\tb",
            "::invalid",
        ] {
            assert!(validate_host(host).is_err());
        }
        for path in ["", "/tmp/数据库.sock"] {
            assert!(
                matches!(Endpoint::Unix(path.into()).try_clone().unwrap(),Endpoint::Unix(copy) if copy==std::path::Path::new(path))
            );
        }
    }
    #[test]
    fn debug_excludes_credentials() {
        let secret = "SYNTHETIC_SECRET_e89ac799";
        let config = ConnectConfig::new(ConnectInputs {
            user: "app".into(),
            password: Some(Arc::new(Zeroizing::new(secret.as_bytes().to_vec()))),
            endpoint: Endpoint::Tcp {
                keepalive: Some(60),
                host: "db".into(),
                port: 3306,
            },
            database: None,
            tls_policy: Arc::new(TlsPolicy::default_auto()),
            server_public_key: None,
            compression: None,
            multi_statements: true,
            local_infile: false,
            encoding: crate::charset::resolve(None, None).unwrap(),
            autocommit: true,
            sql_mode: None,
            init_sql: Arc::default(),
            timeouts: ClientTimeouts::default(),
            server_timeouts: [None, None, None, None],
            decode: decode::Options::default(),
            limits: PacketAndMemoryLimits {
                max_allowed_packet: 1024,
                max_received_packet: 1024,
                result_memory_limit: 1024,
                total_result_memory_limit: 2048,
                statement_cache_size: PacketAndMemoryLimits::DEFAULT_STATEMENT_CACHE_SIZE,
            },
        })
        .unwrap();
        let output = format!("{config:?}");
        assert!(!output.contains(secret));
        assert!(!output.contains(&format!("{:?}", secret.as_bytes())));
        assert!(config.tls_target().is_some());
    }
}
