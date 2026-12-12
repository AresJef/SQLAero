//! rustls trust evaluation with a fresh native system store when requested.

use super::{CaMode, ConfigError, Policy, PreparedCaRoots, owned_bytes, provider};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::collections::TryReserveError;
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct PlatformRoots(rustls::RootCertStore);

impl PlatformRoots {
    pub(super) fn empty() -> Result<Self, ConfigError> {
        Ok(Self(rustls::RootCertStore::empty()))
    }

    pub(super) fn push_certificates(
        &mut self,
        certificates: &[CertificateDer<'static>],
    ) -> Result<(), ConfigError> {
        if certificates.is_empty() {
            return Err(ConfigError::Invalid("ca_file contains no trust anchors"));
        }
        self.0.roots.try_reserve(certificates.len())?;
        for certificate in certificates {
            self.0
                .add(CertificateDer::from(certificate.as_ref()))
                .map_err(ConfigError::InvalidAnchor)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

fn load_system_roots(ca_mode: CaMode) -> Result<rustls::RootCertStore, ConfigError> {
    // Partial loader errors do not discard usable roots. An empty native
    // store cannot satisfy a system trust policy.
    let loaded = rustls_native_certs::load_native_certs();
    let mut roots = rustls::RootCertStore::empty();
    roots.roots.try_reserve_exact(loaded.certs.len())?;
    roots.add_parsable_certificates(loaded.certs);
    if roots.is_empty() {
        return Err(ConfigError::SystemTrustUnavailable {
            ca_mode,
            cause: loaded.errors.into_iter().next(),
        });
    }
    Ok(roots)
}

pub(super) fn trust_policy(
    roots: Option<PreparedCaRoots>,
    check_name: bool,
    ca_mode: CaMode,
) -> Result<Policy, ConfigError> {
    let roots = match roots {
        None => Arc::new(PlatformRoots(load_system_roots(ca_mode)?)),
        Some(PreparedCaRoots(roots)) if ca_mode == CaMode::Append => {
            Arc::new(merge_parsed_roots(roots, load_system_roots(ca_mode)?)?)
        }
        Some(PreparedCaRoots(roots)) => roots,
    };
    Ok(Policy::Verify {
        roots: Some(roots),
        check_name,
        include_system: ca_mode == CaMode::Append,
    })
}

fn merge_parsed_roots(
    roots: Arc<PlatformRoots>,
    system: rustls::RootCertStore,
) -> Result<PlatformRoots, TryReserveError> {
    // rustls takes a contiguous anchor slice. Preserve the existing single
    // chain evaluation and anchor order while using freshly loaded system roots.
    let roots = match Arc::try_unwrap(roots) {
        Ok(mut owned) => {
            owned.0.roots.try_reserve(system.roots.len())?;
            owned.0.roots.extend(system.roots);
            return Ok(owned);
        }
        Err(shared) => shared,
    };
    let roots = &roots.0;
    let mut merged = rustls::RootCertStore::empty();
    merged
        .roots
        .try_reserve_exact(roots.roots.len() + system.roots.len())?;
    for anchor in &roots.roots {
        merged.roots.push(rustls_pki_types::TrustAnchor {
            subject: owned_bytes(anchor.subject.as_ref())?.into(),
            subject_public_key_info: owned_bytes(anchor.subject_public_key_info.as_ref())?.into(),
            name_constraints: anchor
                .name_constraints
                .as_ref()
                .map(|constraints| owned_bytes(constraints.as_ref()).map(Into::into))
                .transpose()?,
        });
    }
    merged.roots.extend(system.roots);
    Ok(PlatformRoots(merged))
}

pub(super) fn verify_platform_trust(
    end: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    name: Option<&ServerName<'_>>,
    anchors: Option<&PlatformRoots>,
    _include_system: bool,
    _ocsp: &[u8],
    now: UnixTime,
) -> Result<(), rustls::Error> {
    let roots = anchors.ok_or_else(|| {
        rustls::Error::General("system trust anchors were not prepared".to_owned())
    })?;
    let certificate = rustls::server::ParsedCertificate::try_from(end)?;
    rustls::client::verify_server_cert_signed_by_trust_anchor(
        &certificate,
        &roots.0,
        intermediates,
        now,
        provider().signature_verification_algorithms.all,
    )?;
    if let Some(name) = name {
        rustls::client::verify_server_name(&certificate, name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::tls::{ca_certificates, prepare_roots};

    #[test]
    fn appending_roots_preserves_order_and_moves_uniquely_owned_anchors() {
        let pem = include_bytes!("../../../tests/fixtures/tls-diagnostics/anchors.pem");
        for shared in [false, true] {
            let explicit = prepare_roots(ca_certificates(pem).unwrap()).unwrap().0;
            let retained = shared.then(|| Arc::clone(&explicit));
            let explicit_subject = explicit.0.roots[0].subject.as_ref().as_ptr();
            let system = Arc::try_unwrap(prepare_roots(ca_certificates(pem).unwrap()).unwrap().0)
                .unwrap()
                .0;
            let system_subject = system.roots[0].subject.as_ref().as_ptr();
            let merged = merge_parsed_roots(explicit, system).unwrap();
            assert_eq!(merged.0.roots.len(), 2);
            assert_eq!(merged.0.roots[0], merged.0.roots[1]);
            assert_eq!(
                merged.0.roots[0].subject.as_ref().as_ptr() == explicit_subject,
                !shared
            );
            assert_eq!(merged.0.roots[1].subject.as_ref().as_ptr(), system_subject);
            if let Some(retained) = retained {
                assert_eq!(retained.0.roots.len(), 1);
                assert_eq!(retained.0.roots[0], merged.0.roots[0]);
            }
        }
    }
}
