//! Windows chain-policy adapter for the two MySQL CA verification modes.
//!
//! The operating system performs certificate and revocation validation. An
//! explicit CA bundle supplies the exclusive roots, or an additional trust
//! path under APPEND. VERIFY_CA omits only hostname matching. Only the
//! explicit root store is shared across calls.

use super::{CaMode, ConfigError, Policy, PreparedCaRoots};
use rustls::{CertificateError, Error};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::ffi::c_void;
use std::io;
use std::ptr;
use windows_sys::Win32::Foundation::{
    CERT_E_CHAINING, CERT_E_CN_NO_MATCH, CERT_E_EXPIRED, CERT_E_INVALID_NAME, CERT_E_REVOKED,
    CERT_E_UNTRUSTEDROOT, CERT_E_WRONG_USAGE, CRYPT_E_REVOKED, FILETIME,
};
use windows_sys::Win32::Security::Cryptography::{
    AUTHTYPE_SERVER, CERT_CHAIN_CACHE_END_CERT, CERT_CHAIN_CONTEXT, CERT_CHAIN_ENGINE_CONFIG,
    CERT_CHAIN_PARA, CERT_CHAIN_POLICY_IGNORE_ALL_REV_UNKNOWN_FLAGS, CERT_CHAIN_POLICY_PARA,
    CERT_CHAIN_POLICY_SSL, CERT_CHAIN_POLICY_STATUS, CERT_CHAIN_REVOCATION_ACCUMULATIVE_TIMEOUT,
    CERT_CHAIN_REVOCATION_CHECK_END_CERT, CERT_CONTEXT, CERT_OCSP_RESPONSE_PROP_ID,
    CERT_SET_PROPERTY_IGNORE_PERSIST_ERROR_FLAG, CERT_STORE_ADD_ALWAYS,
    CERT_STORE_DEFER_CLOSE_UNTIL_LAST_FREE_FLAG, CERT_STORE_PROV_MEMORY,
    CERT_TRUST_IS_OFFLINE_REVOCATION, CERT_TRUST_IS_PARTIAL_CHAIN, CERT_TRUST_IS_UNTRUSTED_ROOT,
    CERT_TRUST_REVOCATION_STATUS_UNKNOWN, CRYPT_INTEGER_BLOB, CertAddEncodedCertificateToStore,
    CertCloseStore, CertCreateCertificateChainEngine, CertFreeCertificateChain,
    CertFreeCertificateChainEngine, CertFreeCertificateContext, CertGetCertificateChain,
    CertOpenStore, CertSetCertificateContextProperty, CertVerifyCertificateChainPolicy,
    HCERTCHAINENGINE, HCERTSTORE, HTTPSPolicyCallbackData, USAGE_MATCH_TYPE_AND, X509_ASN_ENCODING,
};

#[derive(Debug)]
struct Store(HCERTSTORE);

impl Store {
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Open a CryptoAPI memory store with deferred closure."
        )
    )]
    fn memory() -> Result<Self, Error> {
        // SAFETY: The memory-store provider takes no external configuration.
        // Deferred closure keeps individual certificate references valid.
        let handle = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_MEMORY,
                0,
                0,
                CERT_STORE_DEFER_CLOSE_UNTIL_LAST_FREE_FLAG,
                ptr::null(),
            )
        };
        if handle.is_null() {
            return Err(system_error());
        }
        Ok(Self(handle))
    }

    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Import the borrowed DER bytes into the owned certificate store."
        )
    )]
    fn add(&self, data: &[u8]) -> Result<Certificate, Error> {
        let length = u32::try_from(data.len())
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let mut certificate = ptr::null_mut();
        // SAFETY: The store is owned, the exact DER slice remains readable,
        // and the output starts null. Windows copies the encoded certificate.
        let success = unsafe {
            CertAddEncodedCertificateToStore(
                self.0,
                X509_ASN_ENCODING,
                data.as_ptr(),
                length,
                CERT_STORE_ADD_ALWAYS,
                &mut certificate,
            )
        };
        if success == 0 || certificate.is_null() {
            return Err(Error::InvalidCertificate(CertificateError::BadEncoding));
        }
        Ok(Certificate(certificate))
    }
}

impl Drop for Store {
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Close the store handle returned by CertOpenStore exactly once."
        )
    )]
    fn drop(&mut self) {
        // SAFETY: This is the one owned store handle returned by CertOpenStore.
        unsafe { CertCloseStore(self.0, 0) };
    }
}

struct Certificate(*mut CERT_CONTEXT);

impl Drop for Certificate {
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Release the certificate context reference returned by the store."
        )
    )]
    fn drop(&mut self) {
        // SAFETY: The successful add operation returned one owned reference.
        unsafe { CertFreeCertificateContext(self.0) };
    }
}

#[derive(Debug)]
pub(super) struct PlatformRoots {
    store: Store,
    #[cfg(test)]
    count: usize,
}

impl PlatformRoots {
    pub(super) fn empty() -> Result<Self, ConfigError> {
        Ok(Self {
            store: Store::memory()?,
            #[cfg(test)]
            count: 0,
        })
    }

    pub(super) fn push_certificates(
        &mut self,
        certificates: &[CertificateDer<'static>],
    ) -> Result<(), ConfigError> {
        if certificates.is_empty() {
            return Err(ConfigError::Invalid("ca_file contains no trust anchors"));
        }
        // Preserve rustls validation of the entire bundle before CryptoAPI import.
        let mut store = rustls::RootCertStore::empty();
        store.roots.try_reserve_exact(certificates.len())?;
        for certificate in certificates {
            store
                .add(CertificateDer::from(certificate.as_ref()))
                .map_err(ConfigError::InvalidAnchor)?;
        }
        drop(store);
        for certificate in certificates {
            self.store
                .add(certificate.as_ref())
                .map_err(ConfigError::InvalidAnchor)?;
            #[cfg(test)]
            {
                self.count += 1;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.count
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

#[cfg_attr(
    not(test),
    expect(
        unsafe_code,
        reason = "The memory store has no thread affinity and can move with its owner."
    )
)]
// SAFETY: This owns an in-memory CryptoAPI store without a thread-affine
// provider. The handle may be used or closed by the thread owning the store.
unsafe impl Send for PlatformRoots {}

#[cfg_attr(
    not(test),
    expect(
        unsafe_code,
        reason = "CryptoAPI supports concurrent reads of the immutable root store."
    )
)]
// SAFETY: CryptoAPI permits concurrent use of an unchanged memory store.
// Adding certificates requires exclusive Rust access. CertGetCertificateChain
// only consults these roots through a per-verification engine, which borrows
// the store until after its chain contexts and the engine have been freed.
unsafe impl Sync for PlatformRoots {}

struct Engine<'a> {
    handle: HCERTCHAINENGINE,
    _roots: &'a PlatformRoots,
}

impl<'a> Engine<'a> {
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Create a chain engine that borrows the exclusive root store."
        )
    )]
    fn exclusive(roots: &'a PlatformRoots) -> Result<Self, Error> {
        let configuration = CERT_CHAIN_ENGINE_CONFIG {
            cbSize: size_of::<CERT_CHAIN_ENGINE_CONFIG>() as u32,
            hExclusiveRoot: roots.store.0,
            ..Default::default()
        };
        let mut handle = ptr::null_mut();
        // SAFETY: The initialized config and output are valid. The root store
        // is retained until after engine destruction, including error exits.
        if unsafe { CertCreateCertificateChainEngine(&configuration, &mut handle) } == 0
            || handle.is_null()
        {
            return Err(system_error());
        }
        Ok(Self {
            handle,
            _roots: roots,
        })
    }
}

impl Drop for Engine<'_> {
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Free the chain engine before its borrowed root store expires."
        )
    )]
    fn drop(&mut self) {
        // SAFETY: The handle was created successfully and is freed once. The
        // borrowed root store remains live until after this method returns.
        unsafe { CertFreeCertificateChainEngine(self.handle) };
    }
}

struct Chain(*mut CERT_CHAIN_CONTEXT);

impl Drop for Chain {
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Release the chain context returned by CertGetCertificateChain."
        )
    )]
    fn drop(&mut self) {
        // SAFETY: This is the owned successful CertGetCertificateChain output.
        unsafe { CertFreeCertificateChain(self.0) };
    }
}

fn system_error() -> Error {
    Error::General(format!(
        "Windows certificate validation failed: {}",
        io::Error::last_os_error()
    ))
}

fn policy_error(code: u32) -> Error {
    let certificate = match code as i32 {
        CERT_E_EXPIRED => CertificateError::Expired,
        CERT_E_CN_NO_MATCH | CERT_E_INVALID_NAME => CertificateError::NotValidForName,
        CERT_E_UNTRUSTEDROOT | CERT_E_CHAINING => CertificateError::UnknownIssuer,
        CERT_E_WRONG_USAGE => CertificateError::InvalidPurpose,
        CRYPT_E_REVOKED | CERT_E_REVOKED => CertificateError::Revoked,
        _ => {
            return Error::General(format!(
                "Windows SSL certificate policy rejected the chain (HRESULT 0x{code:08X})"
            ));
        }
    };
    Error::InvalidCertificate(certificate)
}

/// Apply the native SSL policy without overriding its trust or revocation
/// decisions. A missing name disables only identity matching, as VERIFY_CA
/// requires. OS trust work is synchronous; the caller rechecks its original
/// deadline after returning, just as for the existing Apple adapter.
#[cfg_attr(
    not(test),
    expect(
        unsafe_code,
        reason = "Attach OCSP data, build and inspect the native chain, and verify its SSL policy."
    )
)]
pub(super) fn verify_platform_trust(
    end: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    name: Option<&ServerName<'_>>,
    anchors: Option<&PlatformRoots>,
    include_system: bool,
    ocsp: &[u8],
    now: UnixTime,
) -> Result<(), rustls::Error> {
    let certificates = Store::memory()?;
    let end = certificates.add(end.as_ref())?;
    for intermediate in intermediates {
        certificates.add(intermediate.as_ref())?;
    }
    if !ocsp.is_empty() {
        let blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(ocsp.len())
                .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?,
            pbData: ocsp.as_ptr().cast_mut(),
        };
        // SAFETY: The certificate is owned and the exact initialized blob and
        // its OCSP bytes outlive the call. Windows copies this property.
        if unsafe {
            CertSetCertificateContextProperty(
                end.0,
                CERT_OCSP_RESPONSE_PROP_ID,
                CERT_SET_PROPERTY_IGNORE_PERSIST_ERROR_FLAG,
                (&blob as *const CRYPT_INTEGER_BLOB).cast(),
            )
        } == 0
        {
            return Err(system_error());
        }
    }
    // Keep the chain engine and its native cache local to this verification.
    let engine = anchors.map(Engine::exclusive).transpose()?;
    let intervals = now
        .as_secs()
        .checked_add(11_644_473_600)
        .and_then(|seconds| seconds.checked_mul(10_000_000))
        .ok_or_else(|| {
            Error::General("certificate verification time exceeds FILETIME".to_owned())
        })?;
    let time = FILETIME {
        dwLowDateTime: intervals as u32,
        dwHighDateTime: (intervals >> 32) as u32,
    };
    let mut usages = [c"1.3.6.1.5.5.7.3.1".as_ptr().cast_mut().cast()];
    let mut parameters = CERT_CHAIN_PARA {
        cbSize: size_of::<CERT_CHAIN_PARA>() as u32,
        dwUrlRetrievalTimeout: 10_000,
        ..Default::default()
    };
    parameters.RequestedUsage.dwType = USAGE_MATCH_TYPE_AND;
    parameters.RequestedUsage.Usage.cUsageIdentifier = 1;
    parameters.RequestedUsage.Usage.rgpszUsageIdentifier = usages.as_mut_ptr();
    // Request the same leaf revocation work and soft-fail treatment for
    // unavailable revocation data as rustls-platform-verifier on Windows.
    // Positive revocation, wrong usage, invalid time and untrusted roots are
    // never ignored. Exclusive anchors never fall back to the system engine.
    let flags = CERT_CHAIN_REVOCATION_CHECK_END_CERT
        | CERT_CHAIN_REVOCATION_ACCUMULATIVE_TIMEOUT
        | CERT_CHAIN_CACHE_END_CERT;
    let build = |handle| {
        let mut chain = ptr::null_mut();
        // SAFETY: The owned certificate, stores and initialized parameters
        // outlive this call. The output starts null and becomes one owned chain.
        if unsafe {
            CertGetCertificateChain(
                handle,
                end.0,
                &time,
                certificates.0,
                &parameters,
                flags,
                ptr::null(),
                &mut chain,
            )
        } == 0
            || chain.is_null()
        {
            return Err(system_error());
        }
        Ok(Chain(chain))
    };
    let mut chain = build(if include_system {
        ptr::null_mut()
    } else {
        engine
            .as_ref()
            .map_or(ptr::null_mut(), |engine| engine.handle)
    })?;
    if include_system && let Some(engine) = &engine {
        // Select an extra-anchor chain only for an otherwise incomplete trust
        // path. This mirrors the platform backend's chain-building strategy,
        // not an OR between two completed policy decisions. Positive time,
        // revocation, signature, usage or constraint failures never trigger it.
        // SAFETY: `chain` owns the successful nonnull chain context.
        let errors = unsafe { (*chain.0).TrustStatus.dwErrorStatus };
        let missing = CERT_TRUST_IS_PARTIAL_CHAIN | CERT_TRUST_IS_UNTRUSTED_ROOT;
        let retryable =
            missing | CERT_TRUST_REVOCATION_STATUS_UNKNOWN | CERT_TRUST_IS_OFFLINE_REVOCATION;
        if errors & missing != 0 && errors & !retryable == 0 {
            chain = build(engine.handle)?;
        }
    }
    let mut hostname: Option<Vec<u16>> = name.map(|name| {
        // Match the selected platform verifier's public DNS policy: the final
        // root label does not change the identity, but Crypt32 compares it
        // literally. ServerName has already validated the original name.
        let text = name.to_str();
        text.strip_suffix('.')
            .unwrap_or(&text)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    });
    let mut extra = HTTPSPolicyCallbackData {
        dwAuthType: AUTHTYPE_SERVER,
        pwszServerName: hostname
            .as_mut()
            .map_or(ptr::null_mut(), |name| name.as_mut_ptr()),
        ..Default::default()
    };
    extra.Anonymous.cbSize = size_of::<HTTPSPolicyCallbackData>() as u32;
    let policy = CERT_CHAIN_POLICY_PARA {
        cbSize: size_of::<CERT_CHAIN_POLICY_PARA>() as u32,
        dwFlags: CERT_CHAIN_POLICY_IGNORE_ALL_REV_UNKNOWN_FLAGS,
        pvExtraPolicyPara: (&mut extra as *mut HTTPSPolicyCallbackData).cast::<c_void>(),
    };
    let mut status = CERT_CHAIN_POLICY_STATUS {
        cbSize: size_of::<CERT_CHAIN_POLICY_STATUS>() as u32,
        ..Default::default()
    };
    // SAFETY: The chain and all policy/name storage outlive the call. The
    // status structure has its required size and valid writable storage.
    if unsafe {
        CertVerifyCertificateChainPolicy(CERT_CHAIN_POLICY_SSL, chain.0, &policy, &mut status)
    } == 0
    {
        return Err(system_error());
    }
    if status.dwError != 0 {
        return Err(policy_error(status.dwError));
    }
    Ok(())
}
