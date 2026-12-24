//! TLS material preparation performed once before opening a connection.

use pkcs8::der::{Decode, Header, Reader, SliceReader, Tag};
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use std::collections::TryReserveError;
use std::sync::{Arc, OnceLock};
use zeroize::Zeroizing;

pub mod info;
pub mod materials;
use materials::{PreparedCaRoots, prepare_roots};

#[cfg_attr(target_vendor = "apple", path = "tls/apple.rs")]
#[cfg_attr(target_os = "windows", path = "tls/windows.rs")]
#[cfg_attr(
    not(any(target_vendor = "apple", target_os = "windows")),
    path = "tls/unix.rs"
)]
mod platform;
use platform::{PlatformRoots, trust_policy, verify_platform_trust};

/// A non-secret explanation of invalid TLS configuration material.
#[derive(Debug, thiserror::Error)]
pub enum MaterialError {
    /// Native material storage could not be reserved.
    #[error("cannot allocate TLS material storage: {0}")]
    Allocation(#[from] TryReserveError),
    /// A certificate bundle was malformed or contained no certificates.
    #[error("invalid or empty X.509 PEM certificate bundle")]
    Certificates,
    /// The key was not a supported PEM private-key document.
    #[error("invalid private-key PEM; expected PKCS#8, RSA PKCS#1 or EC SEC1")]
    PrivateKey,
    /// An encrypted key requires an explicit password.
    #[error("encrypted PKCS#8 private key requires a password")]
    PasswordRequired,
    /// A password was supplied for an unencrypted key.
    #[error("key_password must be None for an unencrypted private key")]
    UnexpectedPassword,
    /// Decryption failed without exposing the password or private key.
    #[error("cannot decrypt PKCS#8 key: incorrect password or unsupported modern encryption")]
    Decryption,
    /// The certificate and key did not have positively confirmed consistency.
    #[error("client certificate and private key do not have a verified matching public key: {0}")]
    KeyPair(rustls::Error),
}

/// Return this project's single explicitly selected cryptographic provider.
#[must_use]
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(aws_lc_rs::default_provider())))
}

/// Parse a leaf-first certificate chain or a trust-anchor PEM bundle.
///
/// # Errors
/// Returns [`MaterialError::Certificates`] for malformed or empty material.
pub fn certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, MaterialError> {
    let mut result = Vec::new();
    for certificate in CertificateDer::pem_slice_iter(pem) {
        let certificate = certificate.map_err(|_| MaterialError::Certificates)?;
        result.try_reserve(1)?;
        result.push(certificate);
    }
    if result.is_empty() {
        return Err(MaterialError::Certificates);
    }
    Ok(result)
}

/// Parse a complete CA-only PEM bundle, allowing surrounding explanation text.
///
/// # Errors
/// Returns a non-secret material failure for a noncertificate PEM section,
/// malformed section, or empty bundle. Client identity chains use the existing
/// [`certificates`] entry point independently of this CA source policy.
pub fn ca_certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, MaterialError> {
    let mut inside = false;
    // The mature reader silently skips unknown PEM labels and permits a new
    // BEGIN to replace an unfinished section. Only CA source policy is stricter:
    // gate labels and complete, unnested sections before delegating decoding.
    // Like that reader, recognize CR and LF and allow trailing ASCII spaces.
    // END markers retain that reader's existing prefix/suffix tolerance.
    // No decoded body or input-derived label is copied into an error.
    for line in pem.split(|byte| matches!(byte, b'\r' | b'\n')) {
        let line = line.trim_ascii_end();
        if line.trim_ascii_start().starts_with(b"-----BEGIN") {
            if inside || line != b"-----BEGIN CERTIFICATE-----" {
                return Err(MaterialError::Certificates);
            }
            inside = true;
        } else if line.trim_ascii_start().starts_with(b"-----END") {
            if !inside || !line.starts_with(b"-----END CERTIFICATE-----") {
                return Err(MaterialError::Certificates);
            }
            inside = false;
        }
    }
    if inside {
        return Err(MaterialError::Certificates);
    }
    let certificates = certificates(pem)?;
    if certificates
        .iter()
        .any(|certificate| certificate.as_ref().is_empty())
    {
        return Err(MaterialError::Certificates);
    }
    Ok(certificates)
}

fn owned_bytes(bytes: &[u8]) -> Result<Vec<u8>, TryReserveError> {
    let mut owned = Vec::new();
    owned.try_reserve_exact(bytes.len())?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

fn validate_der_document(bytes: &[u8]) -> pkcs8::der::Result<()> {
    let mut reader = SliceReader::new(bytes)?;
    let header = Header::decode(&mut reader)?;
    header.tag().assert_eq(Tag::Sequence)?;
    reader.read_slice(header.length())?;
    reader.finish()
}

/// Decode a PEM private key, decrypting modern PBES2 PKCS#8 when necessary.
///
/// Temporary decoded and decrypted key bytes are held in zeroizing buffers.
/// The caller remains responsible for its input, password and returned key.
/// No Python codec or external crypto process is used by this product path.
///
/// # Errors
/// Returns a material error for an unsupported format, missing password,
/// unsupported algorithm, malformed ciphertext or incorrect password.
pub fn private_key(
    pem: &[u8],
    password: Option<&[u8]>,
) -> Result<PrivateKeyDer<'static>, MaterialError> {
    std::str::from_utf8(pem).map_err(|_| MaterialError::PrivateKey)?;
    let mut decoder = pem_rfc7468::Decoder::new(pem).map_err(|_| MaterialError::PrivateKey)?;
    let length = decoder.remaining_len();
    let mut document = Zeroizing::new(Vec::new());
    document.try_reserve_exact(length)?;
    document.resize(length, 0);
    decoder
        .decode(&mut document)
        .map_err(|_| MaterialError::PrivateKey)?;
    validate_der_document(&document).map_err(|_| MaterialError::PrivateKey)?;
    match decoder.type_label() {
        "ENCRYPTED PRIVATE KEY" => {
            let password = password.ok_or(MaterialError::PasswordRequired)?;
            let encrypted = pkcs8::EncryptedPrivateKeyInfoRef::from_der(&document)
                .map_err(|_| MaterialError::PrivateKey)?;
            let mut buffer = Zeroizing::new(owned_bytes(encrypted.encrypted_data.as_ref())?);
            let plaintext = encrypted
                .encryption_algorithm
                .decrypt_in_place(password, &mut buffer)
                .map_err(|_| MaterialError::Decryption)?;
            validate_der_document(plaintext).map_err(|_| MaterialError::Decryption)?;
            Ok(PrivatePkcs8KeyDer::from(owned_bytes(plaintext)?).into())
        }
        "PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY" => {
            if password.is_some() {
                return Err(MaterialError::UnexpectedPassword);
            }
            let parsed = PrivateKeyDer::try_from(document.as_slice())
                .map_err(|_| MaterialError::PrivateKey)?;
            let key = || owned_bytes(&document);
            match parsed {
                PrivateKeyDer::Pkcs1(_) => Ok(PrivatePkcs1KeyDer::from(key()?).into()),
                PrivateKeyDer::Pkcs8(_) => Ok(PrivatePkcs8KeyDer::from(key()?).into()),
                PrivateKeyDer::Sec1(_) => Ok(PrivateSec1KeyDer::from(key()?).into()),
                _ => Err(MaterialError::PrivateKey),
            }
        }
        _ => Err(MaterialError::PrivateKey),
    }
}

/// Build a signing identity only after positively checking its key pair.
///
/// rustls's convenience constructor permits an unknown consistency result.
/// SQLAero's configuration contract requires a successful explicit check.
///
/// # Errors
/// Returns [`MaterialError::KeyPair`] for invalid, inconsistent or unverifiable
/// signing material.
pub fn signing_identity(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    provider: &CryptoProvider,
) -> Result<Arc<CertifiedKey>, MaterialError> {
    let identity = CertifiedKey::from_der(chain, key, provider).map_err(MaterialError::KeyPair)?;
    identity.keys_match().map_err(MaterialError::KeyPair)?;
    Ok(Arc::new(identity))
}

/// The four explicit SSL policies. Endpoint-dependent defaults are resolved
/// before opening a socket; there is no opportunistic downgrade policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Plain transport; no TLS negotiation.
    Disabled,
    /// Require TLS and valid handshake signatures, without authenticating a CA.
    Required,
    /// Require a trusted server certificate chain, without checking its name.
    VerifyCa,
    /// Require a trusted chain and the actual expected DNS or IP identity.
    VerifyIdentity,
}

/// The supported TLS protocol version, parsed once from configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Version {
    /// TLS protocol version 1.2; the default configured minimum.
    #[default]
    Tls12,
    /// TLS protocol version 1.3.
    Tls13,
}

impl Version {
    /// The normalized public spelling of this configured protocol version.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tls12 => "TLSv1.2",
            Self::Tls13 => "TLSv1.3",
        }
    }
}

/// How explicit CA material relates to native system trust.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaMode {
    /// Explicit roots replace system roots; no material means system trust.
    #[default]
    Replace,
    /// Retain native system trust and add the explicit roots.
    Append,
}

impl std::str::FromStr for CaMode {
    type Err = ConfigError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim_matches(|c: char| c.is_ascii_whitespace());
        if value.eq_ignore_ascii_case("replace") {
            Ok(Self::Replace)
        } else if value.eq_ignore_ascii_case("append") {
            Ok(Self::Append)
        } else {
            Err(ConfigError::Invalid("ca_mode must be replace or append"))
        }
    }
}

fn protocol_versions(
    minimum: Version,
    maximum: Option<Version>,
) -> Result<&'static [&'static rustls::SupportedProtocolVersion], ConfigError> {
    static TLS12: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS12];
    static TLS13: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS13];
    static BOTH: [&rustls::SupportedProtocolVersion; 2] =
        [&rustls::version::TLS13, &rustls::version::TLS12];
    if maximum.is_some_and(|maximum| maximum < minimum) {
        return Err(ConfigError::Invalid(
            "min_tls_version exceeds max_tls_version",
        ));
    }
    Ok(match (minimum, maximum) {
        (Version::Tls12, Some(Version::Tls12)) => &TLS12,
        (Version::Tls12, _) => &BOTH,
        (Version::Tls13, _) => &TLS13,
    })
}

/// Validate the configured range without enabling TLS or loading trust.
///
/// # Errors
/// Returns an invalid configuration when the minimum exceeds the maximum.
pub fn validate_range(minimum: Version, maximum: Option<Version>) -> Result<(), ConfigError> {
    protocol_versions(minimum, maximum).map(|_| ())
}

/// A TLS configuration failure, separate from a peer's later handshake error.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Native configuration storage could not be reserved.
    #[error("cannot allocate TLS configuration storage: {0}")]
    Allocation(#[from] TryReserveError),
    /// The actual Apple certificate-decoding failure for one explicit anchor.
    #[cfg(target_vendor = "apple")]
    #[error("ca_file contains an invalid X.509 certificate: {0}")]
    InvalidAnchor(#[source] security_framework::base::Error),
    /// The actual native rustls trust-anchor decoding failure.
    #[cfg(not(target_vendor = "apple"))]
    #[error("ca_file contains an invalid X.509 certificate: {0}")]
    InvalidAnchor(#[source] rustls::Error),
    /// The native root loader returned no usable system trust anchors.
    #[cfg(not(any(target_vendor = "apple", windows)))]
    #[error(
        "system trust source unavailable for ca_mode {ca_mode:?}: no usable trust anchors; native loader diagnostics: {cause:?}"
    )]
    SystemTrustUnavailable {
        /// The selected root-source composition policy.
        ca_mode: CaMode,
        /// The actual first native loader failure, if it reported one.
        #[source]
        cause: Option<rustls_native_certs::Error>,
    },
    /// A declared configuration combination or textual token was invalid.
    #[error("{0}")]
    Invalid(&'static str),
    /// The selected provider or prepared trust material was invalid.
    #[error("cannot prepare TLS configuration: {0}")]
    Tls(#[from] rustls::Error),
}

impl std::str::FromStr for Mode {
    type Err = ConfigError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim_matches(|c: char| c.is_ascii_whitespace());
        for (name, mode) in [
            ("DISABLED", Self::Disabled),
            ("REQUIRED", Self::Required),
            ("VERIFY_CA", Self::VerifyCa),
            ("VERIFY_IDENTITY", Self::VerifyIdentity),
        ] {
            if value.eq_ignore_ascii_case(name) {
                return Ok(mode);
            }
        }
        Err(ConfigError::Invalid(
            "mode must be DISABLED, REQUIRED, VERIFY_CA or VERIFY_IDENTITY",
        ))
    }
}

impl std::str::FromStr for Version {
    type Err = ConfigError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim_matches(|c: char| c.is_ascii_whitespace());
        if !value.is_ascii() {
            return Err(ConfigError::Invalid(
                "TLS version must be TLS 1.2 or TLS 1.3",
            ));
        }
        let value = if value
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("TLSv"))
        {
            &value[4..]
        } else if value
            .get(..3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("TLS"))
        {
            &value[3..]
        } else {
            value
        };
        match value.trim_start_matches([' ', '\t']) {
            "1.2" => Ok(Self::Tls12),
            "1.3" => Ok(Self::Tls13),
            _ => Err(ConfigError::Invalid(
                "TLS version must be TLS 1.2 or TLS 1.3",
            )),
        }
    }
}

/// Build one immutable TLS client configuration from prepared materials.
/// Explicit roots replace the system store unless append is selected. REQUIRED
/// skips chain/name trust only; all modes verify handshake signatures.
///
/// # Errors
/// Returns invalid-combination, trust-material or provider failures. DISABLED
/// accepts no roots or client signing identity and returns None.
pub fn client_config(
    mode: Mode,
    minimum: Version,
    maximum: Option<Version>,
    ca_mode: CaMode,
    roots: Option<Vec<CertificateDer<'static>>>,
    identity: Option<Arc<CertifiedKey>>,
) -> Result<Option<Arc<rustls::ClientConfig>>, ConfigError> {
    build_client_config(
        mode,
        minimum,
        maximum,
        ca_mode,
        roots.map(|roots| move || prepare_roots(roots)),
        identity,
    )
}

/// Build a client configuration reusing an already validated explicit CA
/// snapshot. System roots and trust decisions are still evaluated per policy.
///
/// # Errors
/// Returns invalid-combination, system-trust or provider failures. DISABLED
/// accepts no roots or client signing identity and returns None.
pub fn client_config_with_prepared_roots(
    mode: Mode,
    minimum: Version,
    maximum: Option<Version>,
    ca_mode: CaMode,
    roots: Option<PreparedCaRoots>,
    identity: Option<Arc<CertifiedKey>>,
) -> Result<Option<Arc<rustls::ClientConfig>>, ConfigError> {
    build_client_config(
        mode,
        minimum,
        maximum,
        ca_mode,
        roots.map(|roots| move || Ok(roots)),
        identity,
    )
}

use policy::build_client_config;
pub use policy::{TlsEndpointError, TlsPolicy, TlsTarget, validate_combination};

mod policy {
    #![deny(unsafe_code)]
    use super::*;
    use crate::session::connect::Endpoint;
    use rustls_pki_types::ServerName;
    use std::sync::Mutex;

    pub(super) fn build_client_config(
        mode: Mode,
        minimum: Version,
        maximum: Option<Version>,
        ca_mode: CaMode,
        roots: Option<impl FnOnce() -> Result<PreparedCaRoots, ConfigError>>,
        identity: Option<Arc<CertifiedKey>>,
    ) -> Result<Option<Arc<rustls::ClientConfig>>, ConfigError> {
        Ok(
            prepare_builder(mode, minimum, maximum, ca_mode, roots, identity.is_some())?
                .map(|builder| finish_config(builder, identity, true)),
        )
    }

    /// Check material compatibility without loading any trust sources.
    ///
    /// # Errors
    /// Rejects unused material for disabled or encryption-only transport.
    pub fn validate_combination(
        mode: Mode,
        has_roots: bool,
        has_identity: bool,
    ) -> Result<(), ConfigError> {
        match mode {
            Mode::Disabled if has_roots || has_identity => Err(ConfigError::Invalid(
                "DISABLED conflicts with CA or client certificate material",
            )),
            Mode::Required if has_roots => Err(ConfigError::Invalid(
                "REQUIRED does not accept custom CA material",
            )),
            _ => Ok(()),
        }
    }

    // This rustls state owns the enabled versions and the shared verifier.
    type PreparedBuilder =
        rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert>;

    fn prepare_builder(
        mode: Mode,
        minimum: Version,
        maximum: Option<Version>,
        ca_mode: CaMode,
        roots: Option<impl FnOnce() -> Result<PreparedCaRoots, ConfigError>>,
        has_identity: bool,
    ) -> Result<Option<PreparedBuilder>, ConfigError> {
        use rustls::client::danger::ServerCertVerifier;
        let versions = protocol_versions(minimum, maximum)?;
        validate_combination(mode, roots.is_some(), has_identity)?;
        let provider = provider();
        let verifier: Arc<dyn ServerCertVerifier> = match (mode, roots) {
            (Mode::Disabled, _) => return Ok(None),
            (Mode::VerifyIdentity, None) => Arc::new(rustls_platform_verifier::Verifier::new(
                Arc::clone(&provider),
            )?),
            (Mode::Required, _) => Arc::new(PolicyVerifier {
                provider: Arc::clone(&provider),
                policy: Policy::Required,
            }),
            (Mode::VerifyCa, None) => Arc::new(PolicyVerifier {
                provider: Arc::clone(&provider),
                policy: trust_policy(None, false, ca_mode)?,
            }),
            (Mode::VerifyIdentity | Mode::VerifyCa, Some(prepare)) => Arc::new(PolicyVerifier {
                provider: Arc::clone(&provider),
                policy: trust_policy(Some(prepare()?), mode == Mode::VerifyIdentity, ca_mode)?,
            }),
        };
        let builder = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)?
            .dangerous()
            .with_custom_certificate_verifier(verifier);
        Ok(Some(builder))
    }

    fn finish_config(
        builder: PreparedBuilder,
        identity: Option<Arc<CertifiedKey>>,
        enable_sni: bool,
    ) -> Arc<rustls::ClientConfig> {
        let mut config = match identity {
            Some(identity) => builder.with_client_cert_resolver(Arc::new(
                rustls::sign::SingleCertAndKey::from(identity),
            )),
            None => builder.with_no_client_auth(),
        };
        config.enable_sni = enable_sni;
        Arc::new(config)
    }

    /// The peer identity and its safe diagnostic representation.
    #[derive(Debug)]
    pub struct TlsTarget {
        /// Identity supplied to rustls.
        pub name: ServerName<'static>,
        /// Absent for anonymous Unix sockets.
        pub diagnostic_name: Option<String>,
    }

    /// Endpoint validation failures before trust initialization.
    #[derive(Debug, thiserror::Error)]
    pub enum TlsEndpointError {
        /// Incompatible TLS material.
        #[error(transparent)]
        Config(#[from] ConfigError),
        /// Invalid peer identity.
        #[error("{0}")]
        Invalid(&'static str),
        /// Insufficient space to own the peer name.
        #[error(transparent)]
        Allocation(#[from] TryReserveError),
    }

    type ConfigSlot = OnceLock<Option<Arc<rustls::ClientConfig>>>;

    /// Immutable TLS inputs with per-policy, retryable initialization.
    #[derive(Default)]
    pub struct TlsPolicy {
        mode: Option<Mode>,
        minimum: Version,
        maximum: Option<Version>,
        ca_mode: CaMode,
        roots: Option<PreparedCaRoots>,
        identity: Option<Arc<CertifiedKey>>,
        server_name: Option<ServerName<'static>>,
        cold: Mutex<()>,
        pub(super) prepared: OnceLock<PreparedBuilder>,
        tcp: ConfigSlot,
        pub(super) unix: ConfigSlot,
        #[cfg(test)]
        pub(super) preparations: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        pub(super) builds: std::sync::atomic::AtomicUsize,
    }

    impl TlsPolicy {
        /// Select authenticated TCP or plaintext Unix transport by default.
        #[must_use]
        pub fn default_auto() -> Self {
            Self::default()
        }

        /// Capture prepared inputs without consulting system trust.
        ///
        /// # Errors
        /// Rejects invalid version ranges or incompatible explicit policies.
        pub fn new(
            mode: Option<Mode>,
            minimum: Version,
            maximum: Option<Version>,
            ca_mode: CaMode,
            roots: Option<PreparedCaRoots>,
            identity: Option<Arc<CertifiedKey>>,
            server_name: Option<ServerName<'static>>,
        ) -> Result<Self, ConfigError> {
            validate_range(minimum, maximum)?;
            if let Some(mode) = mode {
                if mode == Mode::Disabled && server_name.is_some() {
                    return Err(ConfigError::Invalid(DISABLED_NAME));
                }
                validate_combination(mode, roots.is_some(), identity.is_some())?;
            }
            Ok(Self {
                mode,
                minimum,
                maximum,
                ca_mode,
                roots,
                identity,
                server_name,
                ..Self::default()
            })
        }

        /// Configured mode before endpoint defaults.
        #[must_use]
        pub fn mode(&self) -> Option<Mode> {
            self.mode
        }

        /// Configured protocol bounds for connection diagnostics.
        #[must_use]
        pub fn versions(&self) -> (Version, Option<Version>) {
            (self.minimum, self.maximum)
        }

        /// Configured trust composition.
        #[must_use]
        pub fn ca_mode(&self) -> CaMode {
            self.ca_mode
        }

        /// Resolve the endpoint-specific default.
        #[must_use]
        pub fn resolved_mode(&self, unix: bool) -> Mode {
            self.mode.unwrap_or(if unix {
                Mode::Disabled
            } else {
                Mode::VerifyIdentity
            })
        }

        fn check_mode(&self, unix: bool) -> Result<Mode, ConfigError> {
            let mode = self.resolved_mode(unix);
            if mode == Mode::Disabled && self.server_name.is_some() {
                return Err(ConfigError::Invalid(DISABLED_NAME));
            }
            if unix && mode == Mode::VerifyIdentity && self.server_name.is_none() {
                return Err(ConfigError::Invalid(
                    "Unix VERIFY_IDENTITY requires an explicit SSL server_name",
                ));
            }
            validate_combination(mode, self.roots.is_some(), self.identity.is_some())?;
            Ok(mode)
        }

        /// Validate the endpoint and freeze its identity without I/O.
        ///
        /// # Errors
        /// Reports incompatible policy, invalid name or allocation failure.
        pub fn validate_endpoint(
            &self,
            endpoint: &Endpoint,
        ) -> Result<Option<TlsTarget>, TlsEndpointError> {
            if self.check_mode(matches!(endpoint, Endpoint::Unix(_)))? == Mode::Disabled {
                return Ok(None);
            }
            let peer = match (&self.server_name,endpoint) {
                (Some(name),_)=>name,
                (None,Endpoint::Unix(_))=>return Ok(Some(TlsTarget{
                    name:ServerName::try_from("sqlaero.invalid").map_err(|_|TlsEndpointError::Invalid("invalid internal Unix TLS identity"))?,
                    diagnostic_name:None,
                })),
                (None,Endpoint::Tcp{host,..})=>&ServerName::try_from(host.as_str()).map_err(|_| {
                    TlsEndpointError::Invalid(
                        "host is not a valid TLS DNS/IP identity; use SSL.server_name when appropriate",
                    )
                })?,
            };
            let mut diagnostic = String::new();
            let name = match peer {
                ServerName::IpAddress(ip) => {
                    use std::fmt::Write;
                    diagnostic.try_reserve_exact(45)?;
                    write!(diagnostic, "{}", std::net::IpAddr::from(*ip))
                        .map_err(|_| TlsEndpointError::Invalid("invalid IP address"))?;
                    ServerName::IpAddress(*ip)
                }
                ServerName::DnsName(dns) => {
                    let host = dns.as_ref();
                    diagnostic.try_reserve_exact(host.len())?;
                    diagnostic.push_str(host);
                    let mut owned = String::new();
                    owned.try_reserve_exact(host.len())?;
                    owned.push_str(host);
                    ServerName::try_from(owned)
                        .map_err(|_| TlsEndpointError::Invalid("invalid TLS DNS identity"))?
                }
                _ => return Err(TlsEndpointError::Invalid("unsupported TLS identity")),
            };
            Ok(Some(TlsTarget {
                name,
                diagnostic_name: Some(diagnostic),
            }))
        }

        /// Warm explicit modes during construction. Automatic modes remain lazy.
        ///
        /// # Errors
        /// Returns trust or provider initialization failures.
        pub fn prebuild(&self) -> Result<(), ConfigError> {
            if self.mode.is_some() {
                self.resolve_client_config(false)?;
            }
            Ok(())
        }

        /// Resolve transport configuration after endpoint validation.
        ///
        /// # Errors
        /// Returns incompatible policy or retryable trust/provider errors.
        pub fn resolve_client_config(
            &self,
            unix: bool,
        ) -> Result<Option<Arc<rustls::ClientConfig>>, ConfigError> {
            let anonymous = unix && self.server_name.is_none();
            let slot = if unix
                && (self.mode.is_none() || (anonymous && self.mode != Some(Mode::Disabled)))
            {
                &self.unix
            } else {
                &self.tcp
            };
            if let Some(config) = slot.get() {
                return Ok(config.clone());
            }
            let _guard = self
                .cold
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(config) = slot.get() {
                return Ok(config.clone());
            }
            let mode = self.check_mode(unix)?;
            let config = if mode == Mode::Disabled {
                None
            } else {
                let builder = if let Some(builder) = self.prepared.get() {
                    builder.clone()
                } else {
                    #[cfg(test)]
                    self.preparations
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let builder = prepare_builder(
                        mode,
                        self.minimum,
                        self.maximum,
                        self.ca_mode,
                        self.roots.clone().map(|roots| move || Ok(roots)),
                        self.identity.is_some(),
                    )?
                    .ok_or(ConfigError::Invalid("missing TLS verifier"))?;
                    let _ = self.prepared.set(builder.clone());
                    builder
                };
                #[cfg(test)]
                self.builds
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(finish_config(builder, self.identity.clone(), !anonymous))
            };
            let _ = slot.set(config.clone());
            Ok(config)
        }
    }
    const DISABLED_NAME: &str = "SSL server_name conflicts with DISABLED transport";

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::Ordering::Relaxed;

        // Conflict checks only inspect presence and must never request a signature.
        #[derive(Debug)]
        struct UnusedKey;

        impl rustls::sign::SigningKey for UnusedKey {
            fn choose_scheme(
                &self,
                _: &[rustls::SignatureScheme],
            ) -> Option<Box<dyn rustls::sign::Signer>> {
                panic!("disabled TLS must not select a signature scheme")
            }

            fn algorithm(&self) -> rustls::SignatureAlgorithm {
                rustls::SignatureAlgorithm::RSA
            }
        }

        #[test]
        fn disabled_name_precedes_material_without_publishing_config() {
            let pem = include_bytes!("../../tests/fixtures/tls-diagnostics/anchors.pem");
            let roots = prepare_roots(ca_certificates(pem).unwrap()).unwrap();
            let identity = Arc::new(CertifiedKey::new(Vec::new(), Arc::new(UnusedKey)));
            let unix = Endpoint::Unix("u.sock".into());
            let name_error = "SSL server_name conflicts with DISABLED transport";
            let material_error = "DISABLED conflicts with CA or client certificate material";

            for (ca, client, named, expected) in [
                (true, false, true, name_error),
                (false, true, true, name_error),
                (true, true, true, name_error),
                (false, false, true, name_error),
                (true, false, false, material_error),
                (false, true, false, material_error),
                (true, true, false, material_error),
            ] {
                let policy = |mode| {
                    TlsPolicy::new(
                        mode,
                        Version::Tls12,
                        None,
                        CaMode::Replace,
                        ca.then(|| roots.clone()),
                        client.then(|| identity.clone()),
                        named.then(|| ServerName::try_from("localhost").unwrap()),
                    )
                };
                let explicit = policy(Some(Mode::Disabled)).err().unwrap();
                let auto = policy(None).unwrap();
                auto.prebuild().unwrap();
                let endpoint = auto.validate_endpoint(&unix).unwrap_err();
                let resolve = auto.resolve_client_config(true).unwrap_err();
                let retry = auto.resolve_client_config(true).unwrap_err();
                assert_eq!(
                    [
                        explicit.to_string(),
                        endpoint.to_string(),
                        resolve.to_string(),
                        retry.to_string()
                    ],
                    [expected; 4],
                    "ca={ca}, client={client}, named={named}"
                );
                assert!(auto.prepared.get().is_none());
                assert!(auto.unix.get().is_none());
                assert!(auto.tcp.get().is_none());
                assert_eq!(auto.preparations.load(Relaxed), 0);
                assert_eq!(auto.builds.load(Relaxed), 0);
            }
        }
    }
}

#[derive(Debug)]
enum Policy {
    Required,
    Verify {
        roots: Option<Arc<PlatformRoots>>,
        check_name: bool,
        include_system: bool,
    },
}

#[derive(Debug)]
struct PolicyVerifier {
    provider: Arc<CryptoProvider>,
    policy: Policy,
}

impl rustls::client::danger::ServerCertVerifier for PolicyVerifier {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &rustls_pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls_pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match &self.policy {
            Policy::Required => (),
            Policy::Verify {
                roots,
                check_name,
                include_system,
            } => {
                verify_platform_trust(
                    end,
                    intermediates,
                    check_name.then_some(name),
                    roots.as_deref(),
                    *include_system,
                    ocsp,
                    now,
                )?;
            }
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
#[path = "../../tests/common/cleanup.rs"]
pub(crate) mod cleanup;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::connect::Endpoint;
    use rustls_pki_types::ServerName;

    fn concurrent_config(policy: &TlsPolicy, unix: bool) -> Arc<rustls::ClientConfig> {
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        policy.resolve_client_config(unix).unwrap().unwrap()
                    })
                })
                .collect();
            let mut configs = handles.into_iter().map(|handle| handle.join().unwrap());
            let first = configs.next().unwrap();
            assert!(configs.all(|config| Arc::ptr_eq(&config, &first)));
            first
        })
    }

    #[test]
    fn endpoint_validation_never_prepares_trust() {
        let tcp = Endpoint::Tcp {
            keepalive: Some(60),
            host: "db.example".into(),
            port: 3306,
        };
        let unix = Endpoint::Unix("/missing/socket".into());
        let auto = TlsPolicy::default_auto();
        assert_eq!(auto.resolved_mode(false), Mode::VerifyIdentity);
        assert_eq!(
            auto.validate_endpoint(&tcp)
                .unwrap()
                .unwrap()
                .diagnostic_name
                .as_deref(),
            Some("db.example")
        );
        let ip = Endpoint::Tcp {
            keepalive: Some(60),
            host: "0:0:0:0:0:0:0:1".into(),
            port: 3306,
        };
        assert_eq!(
            auto.validate_endpoint(&ip)
                .unwrap()
                .unwrap()
                .diagnostic_name
                .as_deref(),
            Some("::1")
        );
        assert!(auto.validate_endpoint(&unix).unwrap().is_none());
        assert!(
            auto.validate_endpoint(&Endpoint::Tcp {
                keepalive: Some(60),
                host: "invalid host".into(),
                port: 1
            })
            .is_err()
        );
        assert_eq!(
            auto.preparations.load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        let explicit = ServerName::try_from("db.example").unwrap();
        let named = TlsPolicy::new(
            None,
            Version::Tls12,
            None,
            CaMode::Replace,
            None,
            None,
            Some(explicit),
        )
        .unwrap();
        assert!(named.validate_endpoint(&unix).is_err());
        for _ in 0..2 {
            assert!(named.resolve_client_config(true).is_err());
            assert!(named.unix.get().is_none());
            assert!(named.prepared.get().is_none());
        }
        let verified = TlsPolicy::new(
            Some(Mode::VerifyIdentity),
            Version::Tls12,
            None,
            CaMode::Replace,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(verified.validate_endpoint(&unix).is_err());
        let required = TlsPolicy::new(
            Some(Mode::Required),
            Version::Tls12,
            None,
            CaMode::Replace,
            None,
            None,
            None,
        )
        .unwrap();
        let target = required.validate_endpoint(&unix).unwrap().unwrap();
        assert_eq!(target.name.to_str(), "sqlaero.invalid");
        assert!(target.diagnostic_name.is_none());
        assert!(validate_combination(Mode::Disabled, false, true).is_err());
        assert!(validate_combination(Mode::Required, true, false).is_err());
    }

    #[test]
    fn concurrent_cold_build_is_unique() {
        let policy = TlsPolicy::default_auto();
        assert!(concurrent_config(&policy, false).enable_sni);
        assert_eq!(policy.builds.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn anonymous_unix_reuses_prebuilt_trust() {
        use std::sync::atomic::Ordering::Relaxed;
        let pem = include_bytes!("../../tests/fixtures/tls-diagnostics/anchors.pem");
        let roots = prepare_roots(ca_certificates(pem).unwrap()).unwrap();
        for (ca_mode, roots) in [(CaMode::Replace, None), (CaMode::Append, Some(roots))] {
            let policy = TlsPolicy::new(
                Some(Mode::VerifyCa),
                Version::Tls12,
                None,
                ca_mode,
                roots,
                None,
                None,
            )
            .unwrap();
            policy.prebuild().unwrap();
            let tcp = policy.resolve_client_config(false).unwrap().unwrap();
            let unix = concurrent_config(&policy, true);
            assert!(tcp.enable_sni);
            assert!(!unix.enable_sni);
            assert!(!Arc::ptr_eq(&tcp, &unix));
            assert_eq!(policy.preparations.load(Relaxed), 1);
            assert_eq!(policy.builds.load(Relaxed), 2);
        }
    }

    #[test]
    fn corrupt_plaintext_der_is_rejected_after_pem_decoding() {
        // DER SEQUENCE containing only a NULL. PEM and the outer DER document
        // decode successfully, but the borrowed key format check rejects it.
        let pem = b"-----BEGIN PRIVATE KEY-----\nMAIFAA==\n-----END PRIVATE KEY-----\n";
        assert!(validate_der_document(b"\x30\x02\x05\x00").is_ok());
        assert!(matches!(
            private_key(pem, None),
            Err(MaterialError::PrivateKey)
        ));
    }

    #[test]
    fn malformed_plaintext_der_document_stays_a_private_key_format_error() {
        for der in [&b"\x30\x03\x05\x00"[..], &b"\x30\x02\x05\x00\x00"[..]] {
            for label in ["PRIVATE KEY", "ENCRYPTED PRIVATE KEY"] {
                let pem =
                    pem_rfc7468::encode_string(label, pem_rfc7468::LineEnding::LF, der).unwrap();
                for password in [None, Some(&b"test password"[..])] {
                    assert!(matches!(
                        private_key(pem.as_bytes(), password),
                        Err(MaterialError::PrivateKey)
                    ));
                }
            }
        }
    }

    #[test]
    fn decrypted_der_document_is_checked_inside_the_decryption_error_boundary() {
        use pkcs8::der::{Encode, asn1::OctetStringRef};
        use pkcs8::pkcs5::pbes2::Parameters;

        let params =
            Parameters::generate_pbkdf2_sha256_aes128cbc(1000, b"fixed test salt", [0x42; 16])
                .unwrap();
        let password = b"test password";
        let complete = b"\x30\x02\x05\x00";
        for der in [
            &complete[..],
            &b"\x30\x03\x05\x00"[..],
            &b"\x30\x02\x05\x00\x00"[..],
        ] {
            let encrypted = params.encrypt(password, der).unwrap();
            let document = pkcs8::EncryptedPrivateKeyInfoRef {
                encryption_algorithm: params.clone().into(),
                encrypted_data: OctetStringRef::new(&encrypted).unwrap(),
            }
            .to_der()
            .unwrap();
            let pem = pem_rfc7468::encode_string(
                "ENCRYPTED PRIVATE KEY",
                pem_rfc7468::LineEnding::LF,
                &document,
            )
            .unwrap();

            assert!(matches!(
                private_key(pem.as_bytes(), None),
                Err(MaterialError::PasswordRequired)
            ));
            if der == complete {
                let key = private_key(pem.as_bytes(), Some(password)).unwrap();
                assert!(matches!(key, PrivateKeyDer::Pkcs8(_)));
                assert_eq!(key.secret_der(), der);
                assert!(matches!(
                    private_key(pem.as_bytes(), Some(b"wrong password")),
                    Err(MaterialError::Decryption)
                ));
            } else {
                assert!(matches!(
                    private_key(pem.as_bytes(), Some(password)),
                    Err(MaterialError::Decryption)
                ));
            }
        }
    }

    #[test]
    fn crypto_provider_is_shared() {
        assert!(Arc::ptr_eq(&provider(), &provider()));
    }

    #[test]
    fn prepared_explicit_roots_are_shared_across_replace_policies() {
        let pem = include_bytes!("../../tests/fixtures/tls-diagnostics/anchors.pem");
        let roots = prepare_roots(ca_certificates(pem).unwrap()).unwrap();
        for (mode, expected_name_check) in [(Mode::VerifyCa, false), (Mode::VerifyIdentity, true)] {
            let policy =
                trust_policy(Some(roots.clone()), expected_name_check, CaMode::Replace).unwrap();
            let Policy::Verify {
                roots: Some(retained),
                check_name,
                include_system,
            } = policy
            else {
                panic!("explicit roots require an explicit trust policy");
            };
            assert!(Arc::ptr_eq(&retained, &roots.0));
            assert_eq!(check_name, expected_name_check);
            assert!(!include_system);
            assert!(
                client_config_with_prepared_roots(
                    mode,
                    Version::Tls12,
                    None,
                    CaMode::Replace,
                    Some(roots.clone()),
                    None,
                )
                .unwrap()
                .is_some()
            );
        }
    }

    #[test]
    fn version_bounds_validate_even_when_tls_is_disabled() {
        assert!(
            client_config(
                Mode::Disabled,
                Version::Tls13,
                Some(Version::Tls12),
                CaMode::Replace,
                None,
                None,
            )
            .is_err()
        );
        assert!(
            client_config(
                Mode::Disabled,
                Version::Tls12,
                Some(Version::Tls13),
                CaMode::Append,
                None,
                None,
            )
            .unwrap()
            .is_none()
        );
        for (minimum, maximum, expected) in [
            (
                Version::Tls12,
                None,
                vec![
                    rustls::ProtocolVersion::TLSv1_3,
                    rustls::ProtocolVersion::TLSv1_2,
                ],
            ),
            (
                Version::Tls12,
                Some(Version::Tls12),
                vec![rustls::ProtocolVersion::TLSv1_2],
            ),
            (
                Version::Tls13,
                Some(Version::Tls13),
                vec![rustls::ProtocolVersion::TLSv1_3],
            ),
        ] {
            assert_eq!(
                protocol_versions(minimum, maximum)
                    .unwrap()
                    .iter()
                    .map(|v| v.version)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn ca_policy_tokens_are_native_and_strict() {
        assert_eq!(" APPEND\t".parse::<CaMode>().unwrap(), CaMode::Append);
        assert_eq!("replace".parse::<CaMode>().unwrap(), CaMode::Replace);
        assert!("add".parse::<CaMode>().is_err());
        assert!("\u{a0}append".parse::<CaMode>().is_err());
    }

    #[test]
    #[ignore = "requires the owned MySQL fixture certificate material"]
    fn explicit_roots_keep_platform_ssl_name_usage_and_time_policy() {
        use rustls::client::danger::ServerCertVerifier;
        use std::time::Duration;

        let root = std::path::PathBuf::from(
            std::env::var_os("SQLAERO_TEST_MYSQL_ROOT").expect("owned fixture root"),
        );
        let chain = certificates(&std::fs::read(root.join("tls/server.pem")).unwrap()).unwrap();
        let ca = certificates(&std::fs::read(root.join("tls/ca.pem")).unwrap()).unwrap();
        let client = certificates(&std::fs::read(root.join("tls/client.pem")).unwrap()).unwrap();
        let now = rustls_pki_types::UnixTime::now();
        let name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
        let wrong = rustls_pki_types::ServerName::try_from("unrelated.invalid").unwrap();
        let identity = PolicyVerifier {
            provider: provider(),
            policy: Policy::Verify {
                roots: Some(prepare_roots(ca.clone()).unwrap().0),
                check_name: true,
                include_system: false,
            },
        };
        let verification = identity.verify_server_cert(&chain[0], &[], &name, &[], now);
        assert!(
            verification.is_ok(),
            "native identity verification: {verification:?}"
        );
        let absolute = rustls_pki_types::ServerName::try_from("localhost.").unwrap();
        assert!(
            identity
                .verify_server_cert(&chain[0], &[], &absolute, &[], now)
                .is_ok()
        );
        assert!(
            identity
                .verify_server_cert(&chain[0], &[], &wrong, &[], now)
                .is_err()
        );
        assert!(
            identity
                .verify_server_cert(&client[0], &[], &name, &[], now)
                .is_err()
        );
        let future = rustls_pki_types::UnixTime::since_unix_epoch(Duration::from_secs(
            now.as_secs() + 30 * 86400,
        ));
        assert!(
            identity
                .verify_server_cert(&chain[0], &[], &name, &[], future)
                .is_err()
        );
        let ca_only = PolicyVerifier {
            provider: provider(),
            policy: Policy::Verify {
                roots: Some(prepare_roots(ca).unwrap().0),
                check_name: false,
                include_system: false,
            },
        };
        assert!(
            ca_only
                .verify_server_cert(&chain[0], &[], &wrong, &[], now)
                .is_ok()
        );
        let wrong_root = PolicyVerifier {
            provider: provider(),
            policy: Policy::Verify {
                roots: Some(prepare_roots(client).unwrap().0),
                check_name: false,
                include_system: false,
            },
        };
        assert!(
            wrong_root
                .verify_server_cert(&chain[0], &[], &name, &[], now)
                .is_err()
        );
    }

    #[test]
    #[ignore = "requires the owned fixture certificates and native system trust"]
    fn appended_roots_preserve_native_name_usage_time_and_unknown_root_rejections() {
        use rustls::client::danger::ServerCertVerifier;
        let root = std::path::PathBuf::from(std::env::var_os("SQLAERO_TEST_MYSQL_ROOT").unwrap());
        let chain = certificates(&std::fs::read(root.join("tls/server.pem")).unwrap()).unwrap();
        let ca = certificates(&std::fs::read(root.join("tls/ca.pem")).unwrap()).unwrap();
        let client = certificates(&std::fs::read(root.join("tls/client.pem")).unwrap()).unwrap();
        let now = rustls_pki_types::UnixTime::now();
        let future = rustls_pki_types::UnixTime::since_unix_epoch(std::time::Duration::from_secs(
            now.as_secs() + 30 * 86400,
        ));
        let name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
        let wrong = rustls_pki_types::ServerName::try_from("unrelated.invalid").unwrap();
        for check_name in [false, true] {
            let verifier = PolicyVerifier {
                provider: provider(),
                policy: trust_policy(
                    Some(prepare_roots(ca.clone()).unwrap()),
                    check_name,
                    CaMode::Append,
                )
                .unwrap(),
            };
            assert!(
                verifier
                    .verify_server_cert(&chain[0], &[], &name, &[], now)
                    .is_ok()
            );
            assert_eq!(
                verifier
                    .verify_server_cert(&chain[0], &[], &wrong, &[], now)
                    .is_ok(),
                !check_name
            );
            assert!(
                verifier
                    .verify_server_cert(&client[0], &[], &name, &[], now)
                    .is_err()
            );
            assert!(
                verifier
                    .verify_server_cert(&chain[0], &[], &name, &[], future)
                    .is_err()
            );
            let wrong_root = PolicyVerifier {
                provider: provider(),
                policy: trust_policy(
                    Some(prepare_roots(client.clone()).unwrap()),
                    check_name,
                    CaMode::Append,
                )
                .unwrap(),
            };
            assert!(
                wrong_root
                    .verify_server_cert(&chain[0], &[], &name, &[], now)
                    .is_err()
            );
        }
    }

    #[test]
    fn mode_and_minimum_version_tokens_are_parsed_once_and_strictly() {
        assert_eq!(
            " verify_identity\t".parse::<Mode>().unwrap(),
            Mode::VerifyIdentity
        );
        for text in ["TLS 1.3", "TLSv1.3", "tlsv\t1.3", "1.3"] {
            assert_eq!(text.parse::<Version>().unwrap(), Version::Tls13);
        }
        for text in ["TLS 1 .3", "TLS1.1", "1.4", "TLS\u{a0}1.3"] {
            assert!(text.parse::<Version>().is_err());
        }
        assert!("PREFERRED".parse::<Mode>().is_err());
    }

    #[test]
    fn directory_is_ordered_complete_nonrecursive_and_follows_file_links() {
        use materials::{DirectoryError, prepare_directory_roots};
        use std::fs;
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/tls-diagnostics/anchors.pem");
        let pem = fs::read(&fixture).unwrap();
        let directory = std::env::temp_dir().join(format!(
            "sqlaero-d-ca-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let cleanup = cleanup::Cleanup::new(|| fs::remove_dir_all(&directory));
        assert!(matches!(
            prepare_directory_roots(&directory),
            Err(DirectoryError::Empty(_))
        ));
        fs::write(directory.join("b.CRT"), [&pem[..], &pem[..]].concat()).unwrap();
        assert_eq!(prepare_directory_roots(&directory).unwrap().0.len(), 2);
        fs::write(directory.join("b.CRT"), &pem).unwrap();
        fs::write(directory.join("a.pem"), &pem).unwrap();
        fs::write(directory.join(".hidden.cer"), &pem).unwrap();
        fs::write(directory.join("README"), b"not PEM").unwrap();
        fs::create_dir(directory.join("sub.pem")).unwrap();
        fs::write(directory.join("sub.pem/ignored.pem"), b"broken").unwrap();
        assert_eq!(prepare_directory_roots(&directory).unwrap().0.len(), 3);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&fixture, directory.join("outside.PEM")).unwrap();
            std::os::unix::fs::symlink(directory.join("sub.pem"), directory.join("linked-dir.CRT"))
                .unwrap();
            assert_eq!(prepare_directory_roots(&directory).unwrap().0.len(), 4);
            std::os::unix::fs::symlink(directory.join("missing"), directory.join("broken.pem"))
                .unwrap();
            assert!(
                matches!(prepare_directory_roots(&directory), Err(DirectoryError::Io { path, .. }) if path.ends_with("broken.pem"))
            );
            fs::remove_file(directory.join("broken.pem")).unwrap();
        }
        fs::write(directory.join("a.pem"), b"broken").unwrap();
        fs::write(directory.join("b.CRT"), b"also broken").unwrap();
        assert!(
            matches!(prepare_directory_roots(&directory), Err(DirectoryError::Material { path, .. }) if path.ends_with("a.pem"))
        );
        cleanup.remove();
    }
}
