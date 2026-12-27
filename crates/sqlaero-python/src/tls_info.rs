//! Immutable TLS diagnostics, converted lazily at the Python boundary.

use crate::{errors, py_util};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::types::{PyDateTime, PyString, PyTzInfo};
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::transport::tls::{
    Mode,
    info::{Certificate, ContentError, Details, DetailsError, Snapshot, UtcDateTime},
};
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

fn cached<'py, T>(
    py: Python<'py>,
    cache: &OnceLock<Py<T>>,
    make: impl FnOnce() -> PyResult<Bound<'py, T>>,
) -> PyResult<Bound<'py, T>> {
    let value = py_util::once_try_init(cache, || {
        let value = make()?;
        py.check_signals()?;
        Ok(value.unbind())
    })?;
    Ok(value.bind(py).clone())
}

fn text<'py>(py: Python<'py>, value: &str) -> PyResult<Bound<'py, PyAny>> {
    PyString::from_bytes(py, value.as_bytes()).map(Bound::into_any)
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Disabled => "DISABLED",
        Mode::Required => "REQUIRED",
        Mode::VerifyCa => "VERIFY_CA",
        Mode::VerifyIdentity => "VERIFY_IDENTITY",
    }
}

/// Read-only facts for one actual TLS connection, independent of its lifetime.
/// Accessing or displaying this object never sends SQL or performs network I/O.
#[pyclass(frozen, name = "TLSInfo", module = "sqlaero", weakref)]
pub(crate) struct TlsInfo {
    snapshot: Arc<Snapshot>,
    cache: TlsInfoCache,
}

#[derive(Default)]
struct TlsInfoCache {
    mode: OnceLock<Py<PyAny>>,
    min_version: OnceLock<Py<PyAny>>,
    max_version: OnceLock<Py<PyAny>>,
    server_name: OnceLock<Py<PyAny>>,
    version: OnceLock<Py<PyAny>>,
    cipher: OnceLock<Py<PyAny>>,
    cipher_id: OnceLock<Py<PyAny>>,
    session_reused: OnceLock<Py<PyAny>>,
    peer_certificates: OnceLock<Py<PyAny>>,
    multiline: OnceLock<Py<PyString>>,
    compact: OnceLock<Py<PyString>>,
}

impl TlsInfo {
    pub(crate) fn new(snapshot: Arc<Snapshot>) -> Self {
        Self {
            snapshot,
            cache: TlsInfoCache::default(),
        }
    }

    fn display<'py>(&self, py: Python<'py>, multiline: bool) -> PyResult<Bound<'py, PyString>> {
        let cache = if multiline {
            &self.cache.multiline
        } else {
            &self.cache.compact
        };
        cached(py, cache, || {
            let sep = if multiline { ",\n    " } else { ", " };
            let start = if multiline {
                "TLSInfo(\n    "
            } else {
                "TLSInfo("
            };
            let end = if multiline { "\n)" } else { ")" };
            let maximum = self.snapshot.max_version.map(|v| v.as_str());
            let maximum = maximum.map_or_else(
                || Ok(Cow::Borrowed("None")),
                |v| errors::message(py, format_args!("{v:?}")).map(Cow::Owned),
            )?;
            let name = self.snapshot.server_name.as_deref().map_or_else(
                || Ok(Cow::Borrowed("None")),
                |v| errors::message(py, format_args!("{v:?}")).map(Cow::Owned),
            )?;
            let rendered = errors::message(
                py,
                format_args!(
                    "{start}mode={:?}{sep}min_version={:?}{sep}max_version={maximum}{sep}server_name={name}{sep}version={:?}{sep}cipher={:?}{sep}cipher_id={}{sep}session_reused={}{sep}peer_certificates=<{} certificates>{end}",
                    mode_name(self.snapshot.mode),
                    self.snapshot.min_version.as_str(),
                    self.snapshot.version.as_str(),
                    self.snapshot.cipher,
                    self.snapshot.cipher_id,
                    if self.snapshot.session_reused {
                        "True"
                    } else {
                        "False"
                    },
                    self.snapshot.peer_certificates.len()
                ),
            )?;
            PyString::from_bytes(py, rendered.as_bytes())
        })
    }
}

#[pymethods]
impl TlsInfo {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "TLSInfo objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    /// The resolved verification policy used by this TLS connection.
    #[getter]
    fn mode<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.mode, || {
            text(py, mode_name(self.snapshot.mode))
        })
    }
    /// The normalized configured minimum TLS version, not the negotiated result.
    #[getter]
    fn min_version<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.min_version, || {
            text(py, self.snapshot.min_version.as_str())
        })
    }
    /// The extra configured maximum TLS version, or None when not restricted.
    #[getter]
    fn max_version<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.max_version, || {
            self.snapshot.max_version.map_or_else(
                || Ok(py.None().into_bound(py)),
                |version| text(py, version.as_str()),
            )
        })
    }
    /// The actual configured DNS/IP target, or None for an unnamed Unix target.
    #[getter]
    fn server_name<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.server_name, || {
            self.snapshot
                .server_name
                .as_deref()
                .map_or_else(|| Ok(py.None().into_bound(py)), |name| text(py, name))
        })
    }
    /// The actual negotiated protocol version, normalized as TLSv1.2 or TLSv1.3.
    #[getter]
    fn version<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.version, || {
            text(py, self.snapshot.version.as_str())
        })
    }
    /// The actual negotiated cipher suite's canonical IANA name.
    #[getter]
    fn cipher<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.cipher, || text(py, self.snapshot.cipher))
    }
    /// The exact 16-bit TLS cipher suite number as int.
    #[getter]
    fn cipher_id<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.cipher_id, || {
            py_util::int_u64(py, u64::from(self.snapshot.cipher_id)).map(Bound::into_any)
        })
    }
    /// True only when the native TLS engine reports a resumed handshake.
    #[getter]
    fn session_reused<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.session_reused, || {
            py_util::bool_obj(py, self.snapshot.session_reused).map(Bound::into_any)
        })
    }
    /// An immutable tuple of read-only peer certificates, in original order.
    /// This is the saved peer identity, not the verifier's constructed trust path.
    #[getter]
    fn peer_certificates<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.peer_certificates, || {
            let mut items = Vec::new();
            items
                .try_reserve_exact(self.snapshot.peer_certificates.len())
                .map_err(|_| errors::memory_error(py))?;
            for (index, certificate) in self.snapshot.peer_certificates.iter().enumerate() {
                items.push(
                    Py::new(py, TlsCertificate::new(Arc::clone(certificate), index))?.into_any(),
                );
                py.check_signals()?;
            }
            py_util::tuple_from_ready_vec(py, items).map(Bound::into_any)
        })
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        for cell in [
            &self.cache.mode,
            &self.cache.min_version,
            &self.cache.max_version,
            &self.cache.server_name,
            &self.cache.version,
            &self.cache.cipher,
            &self.cache.cipher_id,
            &self.cache.session_reused,
            &self.cache.peer_certificates,
        ] {
            visit.call(cell.get())?;
        }
        visit.call(self.cache.multiline.get())?;
        visit.call(self.cache.compact.get())
    }

    /// Return a multiline str; peer certificates appear only as a count summary.
    fn __str__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        self.display(py, true)
    }
    /// Return a compact str without parsing or expanding any peer certificate.
    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        self.display(py, false)
    }
}

/// One read-only peer certificate, retained independently of its original chain.
/// Structured details and SHA-256 are prepared only when explicitly requested.
#[pyclass(frozen, name = "TLSCertificate", module = "sqlaero", weakref)]
pub(crate) struct TlsCertificate {
    certificate: Arc<Certificate>,
    index: usize,
    cache: TlsCertificateCache,
}

#[derive(Default)]
struct TlsCertificateCache {
    subject: OnceLock<Py<PyAny>>,
    issuer: OnceLock<Py<PyAny>>,
    serial_number: OnceLock<Py<PyAny>>,
    version: OnceLock<Py<PyAny>>,
    not_before: OnceLock<Py<PyAny>>,
    not_after: OnceLock<Py<PyAny>>,
    dns_names: OnceLock<Py<PyAny>>,
    ip_addresses: OnceLock<Py<PyAny>>,
    is_ca: OnceLock<Py<PyAny>>,
    signature_algorithm_oid: OnceLock<Py<PyAny>>,
    public_key_algorithm_oid: OnceLock<Py<PyAny>>,
    fingerprint_sha256: OnceLock<Py<PyAny>>,
    der: OnceLock<Py<PyAny>>,
    pem: OnceLock<Py<PyAny>>,
    multiline: OnceLock<Py<PyString>>,
    compact: OnceLock<Py<PyString>>,
}

// This cache has only exact immutable Python values, including UTC datetimes
// and tuples of exact strings. No value can point back to either frozen class.
#[derive(Clone, Copy)]
enum DetailField {
    Subject,
    Issuer,
    SerialNumber,
    Version,
    NotBefore,
    NotAfter,
    DnsNames,
    IpAddresses,
    IsCa,
    SignatureAlgorithmOid,
    PublicKeyAlgorithmOid,
}

impl DetailField {
    const ALL: [Self; 11] = [
        Self::Subject,
        Self::Issuer,
        Self::SerialNumber,
        Self::Version,
        Self::NotBefore,
        Self::NotAfter,
        Self::DnsNames,
        Self::IpAddresses,
        Self::IsCa,
        Self::SignatureAlgorithmOid,
        Self::PublicKeyAlgorithmOid,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Subject => "subject",
            Self::Issuer => "issuer",
            Self::SerialNumber => "serial_number",
            Self::Version => "version",
            Self::NotBefore => "not_before",
            Self::NotAfter => "not_after",
            Self::DnsNames => "dns_names",
            Self::IpAddresses => "ip_addresses",
            Self::IsCa => "is_ca",
            Self::SignatureAlgorithmOid => "signature_algorithm_oid",
            Self::PublicKeyAlgorithmOid => "public_key_algorithm_oid",
        }
    }

    fn content_error(self, details: &Details) -> Option<&ContentError> {
        match self {
            Self::Subject => details.subject.as_ref().err(),
            Self::Issuer => details.issuer.as_ref().err(),
            Self::DnsNames => details.dns_names.as_ref().err(),
            Self::IpAddresses => details.ip_addresses.as_ref().err(),
            Self::IsCa => details.is_ca.as_ref().err(),
            Self::SignatureAlgorithmOid => details.signature_algorithm_oid.as_ref().err(),
            Self::PublicKeyAlgorithmOid => details.public_key_algorithm_oid.as_ref().err(),
            Self::SerialNumber | Self::Version | Self::NotBefore | Self::NotAfter => None,
        }
    }
}

fn validity_representable(value: UtcDateTime) -> bool {
    (1..=9999).contains(&value.year) && value.nanosecond.is_multiple_of(1000)
}

const VALIDITY_ERROR: &str = "validity time cannot be represented exactly as Python datetime";

impl TlsCertificate {
    fn new(certificate: Arc<Certificate>, index: usize) -> Self {
        Self {
            certificate,
            index,
            cache: TlsCertificateCache::default(),
        }
    }
    fn content(&self, py: Python<'_>, field: DetailField, source: &ContentError) -> PyErr {
        errors::tls_certificate(py, self.index, field.name(), source)
    }
    fn details(&self, py: Python<'_>, field: DetailField) -> PyResult<&Details> {
        self.prepared_details(py)?
            .map_err(|source| self.content(py, field, source))
    }
    fn prepared_details(&self, py: Python<'_>) -> PyResult<Result<&Details, &ContentError>> {
        match self.certificate.details() {
            Ok(details) => Ok(Ok(details)),
            Err(DetailsError::Content(error)) => Ok(Err(error)),
            Err(DetailsError::Allocation(_)) => Err(errors::memory_error(py)),
            Err(DetailsError::Invariant(message)) => {
                Err(errors::client(py, ClientErrorCode::InternalState, message))
            }
        }
    }
    fn datetime<'py>(
        &self,
        py: Python<'py>,
        field: DetailField,
        value: UtcDateTime,
    ) -> PyResult<Bound<'py, PyAny>> {
        if !validity_representable(value) {
            return Err(self.content(py, field, &ContentError::representation(VALIDITY_ERROR)));
        }
        let utc = PyTzInfo::utc(py)?;
        PyDateTime::new(
            py,
            value.year,
            value.month,
            value.day,
            value.hour,
            value.minute,
            value.second,
            value.nanosecond / 1000,
            Some(&utc),
        )
        .map(Bound::into_any)
    }
    fn names<'py>(
        &self,
        py: Python<'py>,
        field: DetailField,
        names: &Result<Vec<String>, ContentError>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let names = names
            .as_ref()
            .map_err(|source| self.content(py, field, source))?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(names.len())
            .map_err(|_| errors::memory_error(py))?;
        for name in names {
            values.push(text(py, name)?.unbind());
            py.check_signals()?;
        }
        crate::py_util::tuple_from_ready_vec(py, values).map(Bound::into_any)
    }
    fn fingerprint(&self) -> [u8; 64] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut output = [0; 64];
        for (index, byte) in self.certificate.fingerprint().iter().enumerate() {
            output[index * 2] = HEX[usize::from(byte >> 4)];
            output[index * 2 + 1] = HEX[usize::from(byte & 15)];
        }
        output
    }
    fn detail_value<'py, 'details>(
        &self,
        py: Python<'py>,
        field: DetailField,
        details: impl FnOnce() -> PyResult<&'details Details>,
    ) -> PyResult<Bound<'py, PyAny>> {
        use DetailField::*;
        let cache = match field {
            Subject => &self.cache.subject,
            Issuer => &self.cache.issuer,
            SerialNumber => &self.cache.serial_number,
            Version => &self.cache.version,
            NotBefore => &self.cache.not_before,
            NotAfter => &self.cache.not_after,
            DnsNames => &self.cache.dns_names,
            IpAddresses => &self.cache.ip_addresses,
            IsCa => &self.cache.is_ca,
            SignatureAlgorithmOid => &self.cache.signature_algorithm_oid,
            PublicKeyAlgorithmOid => &self.cache.public_key_algorithm_oid,
        };
        cached(py, cache, || {
            py.check_signals()?;
            let details = details()?;
            let content = |source: &ContentError| self.content(py, field, source);
            match field {
                Subject => text(py, details.subject.as_ref().map_err(content)?),
                Issuer => text(py, details.issuer.as_ref().map_err(content)?),
                SerialNumber => {
                    py_util::int_bigint(py, &details.serial_number).map(Bound::into_any)
                }
                Version => py_util::int_u64(py, u64::from(details.version)).map(Bound::into_any),
                NotBefore => self.datetime(py, field, details.not_before),
                NotAfter => self.datetime(py, field, details.not_after),
                DnsNames => self.names(py, field, &details.dns_names),
                IpAddresses => self.names(py, field, &details.ip_addresses),
                IsCa => py_util::bool_obj(py, *details.is_ca.as_ref().map_err(content)?)
                    .map(Bound::into_any),
                SignatureAlgorithmOid => text(
                    py,
                    details.signature_algorithm_oid.as_ref().map_err(content)?,
                ),
                PublicKeyAlgorithmOid => text(
                    py,
                    details.public_key_algorithm_oid.as_ref().map_err(content)?,
                ),
            }
        })
    }

    fn display<'py>(&self, py: Python<'py>, multiline: bool) -> PyResult<Bound<'py, PyString>> {
        let cache = if multiline {
            &self.cache.multiline
        } else {
            &self.cache.compact
        };
        cached(py, cache, || {
            let mut rendered = String::new();
            let mut append = |value: &str| -> PyResult<()> {
                rendered
                    .try_reserve(value.len())
                    .map_err(|_| errors::memory_error(py))?;
                rendered.push_str(value);
                Ok(())
            };
            append(if multiline {
                "TLSCertificate(\n    "
            } else {
                "TLSCertificate("
            })?;
            let sep = if multiline { ",\n    " } else { ", " };
            let details = self.prepared_details(py)?;
            for (index, field) in DetailField::ALL.into_iter().enumerate() {
                if index != 0 {
                    append(sep)?;
                }
                let name = field.name();
                append(name)?;
                append("=")?;
                let details = match details {
                    Ok(details) => details,
                    Err(error) => {
                        append(&errors::message(
                            py,
                            format_args!("<unavailable: {error}>"),
                        )?)?;
                        continue;
                    }
                };
                if let Some(error) = field.content_error(details) {
                    append(&errors::message(
                        py,
                        format_args!("<unavailable: {error}>"),
                    )?)?;
                    continue;
                }
                match field {
                    DetailField::DnsNames | DetailField::IpAddresses => {
                        let names = match field {
                            DetailField::DnsNames => &details.dns_names,
                            _ => &details.ip_addresses,
                        };
                        let names = names
                            .as_ref()
                            .map_err(|source| self.content(py, field, source))?;
                        if names.len() > 1 {
                            // Show the total without materializing a full Python tuple.
                            py.check_signals()?;
                            append(&errors::message(
                                py,
                                format_args!(
                                    "<{} entries; complete tuple available as .{name}>",
                                    names.len()
                                ),
                            )?)?;
                            continue;
                        }
                    }
                    DetailField::SerialNumber => {
                        append(&errors::message(
                            py,
                            format_args!("{}", details.serial_number),
                        )?)?;
                        continue;
                    }
                    DetailField::NotBefore | DetailField::NotAfter => {
                        let value = match field {
                            DetailField::NotBefore => details.not_before,
                            _ => details.not_after,
                        };
                        if !validity_representable(value) {
                            append(
                                "<unavailable: validity time cannot be represented exactly as Python datetime>",
                            )?;
                            continue;
                        }
                    }
                    _ => {}
                }
                // Convert a single value at a time. Resource and signal failures propagate.
                let value = self.detail_value(py, field, || Ok(details))?;
                append(value.repr()?.to_str()?)?;
            }
            append(sep)?;
            append("fingerprint_sha256=")?;
            append(self.fingerprint_sha256(py)?.repr()?.to_str()?)?;
            append(if multiline { "\n)" } else { ")" })?;
            PyString::from_bytes(py, rendered.as_bytes())
        })
    }
}

#[pymethods]
impl TlsCertificate {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "TLSCertificate objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    /// The complete Subject DN; decoded attribute values are quoted and escaped.
    #[getter]
    fn subject<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::Subject, || {
            self.details(py, DetailField::Subject)
        })
    }
    /// The complete Issuer DN, with the same display convention as subject.
    #[getter]
    fn issuer<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::Issuer, || {
            self.details(py, DetailField::Issuer)
        })
    }
    /// The exact certificate serial number as an arbitrary-precision int.
    #[getter]
    fn serial_number<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::SerialNumber, || {
            self.details(py, DetailField::SerialNumber)
        })
    }
    /// The human X.509 version number; v3 is 3, independent of the TLS version.
    #[getter]
    fn version<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::Version, || {
            self.details(py, DetailField::Version)
        })
    }
    /// The absolute validity start as datetime.datetime with timezone.utc.
    #[getter]
    fn not_before<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::NotBefore, || {
            self.details(py, DetailField::NotBefore)
        })
    }
    /// The absolute validity end as datetime.datetime with timezone.utc.
    #[getter]
    fn not_after<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::NotAfter, || {
            self.details(py, DetailField::NotAfter)
        })
    }
    /// SAN DNS names as tuple[str, ...], preserving order and duplicates.
    /// Missing DNS names produce (); malformed dependent content raises DataError.
    #[getter]
    fn dns_names<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::DnsNames, || {
            self.details(py, DetailField::DnsNames)
        })
    }
    /// SAN IPv4/IPv6 addresses as canonical strings, preserving order/duplicates.
    #[getter]
    fn ip_addresses<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::IpAddresses, || {
            self.details(py, DetailField::IpAddresses)
        })
    }
    /// The basicConstraints CA bit; missing means False, malformed raises DataError.
    #[getter]
    fn is_ca<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::IsCa, || {
            self.details(py, DetailField::IsCa)
        })
    }
    /// The outer certificate signature algorithm's dotted-decimal OID.
    #[getter]
    fn signature_algorithm_oid<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::SignatureAlgorithmOid, || {
            self.details(py, DetailField::SignatureAlgorithmOid)
        })
    }
    /// The SubjectPublicKeyInfo public-key algorithm's dotted-decimal OID.
    #[getter]
    fn public_key_algorithm_oid<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.detail_value(py, DetailField::PublicKeyAlgorithmOid, || {
            self.details(py, DetailField::PublicKeyAlgorithmOid)
        })
    }
    /// SHA-256 of original DER as 64 lowercase hex characters, computed once.
    /// This property remains available when structured certificate details fail.
    #[getter]
    fn fingerprint_sha256<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.fingerprint_sha256, || {
            py.check_signals()?;
            PyString::from_bytes(py, &self.fingerprint()).map(Bound::into_any)
        })
    }
    /// Return exact original DER as bytes, independent of detail parsing.
    fn to_der<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.der, || {
            py.check_signals()?;
            py_util::bytes(py, self.certificate.der())
        })
    }
    /// Return the same DER as CERTIFICATE PEM str, LF/64-column/final newline.
    fn to_pem<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        cached(py, &self.cache.pem, || {
            py.check_signals()?;
            let pem = self.certificate.pem().map_err(|error| {
                if error.is_resource() {
                    errors::memory_error(py)
                } else {
                    errors::client_format(
                        py,
                        ClientErrorCode::InternalState,
                        format_args!("cannot encode original certificate DER: {error}"),
                    )
                }
            })?;
            text(py, &pem)
        })
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        for cell in [
            &self.cache.subject,
            &self.cache.issuer,
            &self.cache.serial_number,
            &self.cache.version,
            &self.cache.not_before,
            &self.cache.not_after,
            &self.cache.dns_names,
            &self.cache.ip_addresses,
            &self.cache.is_ca,
            &self.cache.signature_algorithm_oid,
            &self.cache.public_key_algorithm_oid,
            &self.cache.fingerprint_sha256,
            &self.cache.der,
            &self.cache.pem,
        ] {
            visit.call(cell.get())?;
        }
        visit.call(self.cache.multiline.get())?;
        visit.call(self.cache.compact.get())
    }

    /// Return all twelve fields as a multiline str; explicit use may parse details.
    /// Multi-entry DNS/IP collections show their total count and complete-property
    /// name. Empty and single-entry tuples retain their complete representation.
    /// Deterministic content failures appear as unavailable markers.
    fn __str__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        self.display(py, true)
    }
    /// Return a compact str in the same field order and DNS/IP summary policy.
    /// No PEM or complete multi-entry name tuple is expanded by display.
    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        self.display(py, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlaero_core::transport::tls::{self, Version};

    #[test]
    fn t8_tls_diagnostics_keep_named_cached_values_and_are_collectible() {
        Python::initialize();
        Python::attach(|py| {
            let der = tls::certificates(include_bytes!(
                "../../sqlaero-core/tests/fixtures/tls-diagnostics/rich.pem"
            ))
            .unwrap()
            .remove(0);
            let snapshot = Snapshot {
                mode: Mode::VerifyIdentity,
                min_version: Version::Tls12,
                max_version: None,
                server_name: Some("db.example.invalid".to_owned()),
                version: Version::Tls13,
                cipher: "TLS_AES_128_GCM_SHA256",
                cipher_id: 0x1301,
                session_reused: false,
                peer_certificates: vec![Arc::new(Certificate::new(der))],
            };
            let locals = py_util::dict_new(py).unwrap();
            locals
                .set_item(
                    "info",
                    Py::new(py, TlsInfo::new(Arc::new(snapshot))).unwrap(),
                )
                .unwrap();
            py.run(
                c"
import gc
import hashlib
import pickle
import weakref

certificate, = info.peer_certificates
assert repr(info) == (
    'TLSInfo(mode=\"VERIFY_IDENTITY\", min_version=\"TLSv1.2\", max_version=None, '
    'server_name=\"db.example.invalid\", version=\"TLSv1.3\", cipher=\"TLS_AES_128_GCM_SHA256\", '
    'cipher_id=4865, session_reused=False, peer_certificates=<1 certificates>)'
)
assert certificate.serial_number == 0x0102030405060708090a0b0c0d0e0f1011121314
assert certificate.dns_names == ('db.example.invalid', '*.internal.invalid', 'db.example.invalid')
assert certificate.ip_addresses == ('192.0.2.10', '2001:db8::1', '192.0.2.10')
assert certificate.fingerprint_sha256 == hashlib.sha256(certificate.to_der()).hexdigest()
assert '<3 entries; complete tuple available as .dns_names>' in repr(certificate)
assert '<3 entries; complete tuple available as .ip_addresses>' in str(certificate)
for obj, names in [
    (info, 'mode min_version max_version server_name version cipher cipher_id session_reused peer_certificates'),
    (certificate, 'subject issuer serial_number version not_before not_after dns_names ip_addresses is_ca '
                  'signature_algorithm_oid public_key_algorithm_oid fingerprint_sha256'),
]:
    for action in (obj.__reduce__, lambda: obj.__reduce_ex__(object()),
                   *(lambda protocol=i: pickle.dumps(obj, protocol) for i in range(pickle.HIGHEST_PROTOCOL + 1))):
        try:
            action()
        except TypeError as error:
            assert str(error) == type(obj).__name__ + ' objects cannot be pickled'
        else:
            raise AssertionError(type(obj))
    del action
    assert repr(obj) is repr(obj)
    assert str(obj) is str(obj)
    values = {name: getattr(obj, name) for name in names.split()}
    referents = gc.get_referents(obj)
    for name, value in values.items():
        assert value is getattr(obj, name), name
        assert any(value is edge for edge in referents), name
    del obj, referents, value, values
assert certificate.to_der() is certificate.to_der()
assert certificate.to_pem() is certificate.to_pem()
info_ref, cert_ref = weakref.ref(info), weakref.ref(certificate)
cycle = [info, certificate]
cycle.append(cycle)
del info, certificate, cycle
gc.collect()
assert info_ref() is None and cert_ref() is None
",
                Some(&locals),
                None,
            )
            .unwrap();
        });
    }
}
