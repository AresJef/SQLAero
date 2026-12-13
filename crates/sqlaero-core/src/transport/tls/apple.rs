//! Apple SSL trust evaluation with optional explicit anchors.

use super::{CaMode, ConfigError, Policy, PreparedCaRoots};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use security_framework::certificate::SecCertificate;

#[derive(Debug)]
pub(super) struct PlatformRoots(Vec<SecCertificate>);

impl PlatformRoots {
    pub(super) fn empty() -> Result<Self, ConfigError> {
        Ok(Self(Vec::new()))
    }

    pub(super) fn push_certificates(
        &mut self,
        certificates: &[CertificateDer<'static>],
    ) -> Result<(), ConfigError> {
        if certificates.is_empty() {
            return Err(ConfigError::Invalid("ca_file contains no trust anchors"));
        }
        self.0.try_reserve(certificates.len())?;
        for certificate in certificates {
            self.0.push(
                SecCertificate::from_der(certificate.as_ref())
                    .map_err(ConfigError::InvalidAnchor)?,
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

pub(super) fn trust_policy(
    roots: Option<PreparedCaRoots>,
    check_name: bool,
    ca_mode: CaMode,
) -> Result<Policy, ConfigError> {
    Ok(Policy::Verify {
        include_system: roots.is_none() || ca_mode == CaMode::Append,
        roots: roots.map(|prepared| prepared.0),
        check_name,
    })
}

pub(super) fn verify_platform_trust(
    end: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    name: Option<&ServerName<'_>>,
    anchors: Option<&PlatformRoots>,
    include_system: bool,
    ocsp: &[u8],
    now: UnixTime,
) -> Result<(), rustls::Error> {
    use core_foundation::date::CFDate;
    use core_foundation_sys::date::kCFAbsoluteTimeIntervalSince1970;
    use security_framework::{
        policy::SecPolicy, secure_transport::SslProtocolSide, trust::SecTrust,
    };
    let certificates = std::iter::once(end)
        .chain(intermediates.iter())
        .map(|certificate| SecCertificate::from_der(certificate.as_ref()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Read the Core Foundation epoch constant exported by Apple."
        )
    )]
    // SAFETY: CoreFoundation owns this immutable, exported epoch constant.
    let epoch = unsafe { kCFAbsoluteTimeIntervalSince1970 };
    let date = CFDate::new(now.as_secs() as f64 - epoch);
    let hostname = name.map(ServerName::to_str);
    let policy = SecPolicy::create_ssl(SslProtocolSide::SERVER, hostname.as_deref());
    let mut trust = SecTrust::create_with_certificates(&certificates, &[policy])
        .map_err(|error| rustls::Error::General(error.to_string()))?;
    if let Some(anchors) = anchors {
        trust
            .set_anchor_certificates(&anchors.0)
            .map_err(|error| rustls::Error::General(error.to_string()))?;
        // Root-source composition does not replace the native SSL policy,
        // including its applicable revocation rules.
        trust
            .set_trust_anchor_certificates_only(!include_system)
            .map_err(|error| rustls::Error::General(error.to_string()))?;
    }
    trust
        .set_trust_verify_date(&date)
        .map_err(|error| rustls::Error::General(error.to_string()))?;
    if !ocsp.is_empty() {
        trust
            .set_trust_ocsp_response(std::iter::once(ocsp))
            .map_err(|error| rustls::Error::General(error.to_string()))?;
    }
    // Preserve the system policy, including its possible synchronous work.
    // The connection driver checks the original deadline after this call; it
    // does not pretend that OS trust evaluation can be instantly preempted.
    trust
        .evaluate_with_error()
        .map_err(|error| rustls::Error::General(error.to_string()))
}
