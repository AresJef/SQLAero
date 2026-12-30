//! Filesystem material loading for one immutable TLS configuration snapshot.

use super::{ConfigError, MaterialError, PlatformRoots, ca_certificates};
use crate::transport::open_regular_file;
use rustls_pki_types::CertificateDer;
use std::borrow::Cow;
use std::collections::TryReserveError;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use zeroize::Zeroizing;

/// Maximum size of a client certificate chain, private key or server key.
pub const MATERIAL_LIMIT: usize = 4 * 1024 * 1024;
/// Maximum size of a CA bundle or the combined contents of a CA directory.
pub const CA_LIMIT: usize = 32 * 1024 * 1024;
const MEMBER_LIMIT: usize = 1024;

/// Local material failures retain the distinction between input and resources.
#[derive(Debug, thiserror::Error)]
pub enum MaterialReadError {
    /// The source exceeded its byte budget.
    #[error("material exceeds the configured byte limit")]
    Limit,
    /// The operating system could not open or read the selected source.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Native storage could not be reserved.
    #[error(transparent)]
    Allocation(#[from] TryReserveError),
    /// The supplied public key was not a supported SPKI PEM.
    #[error("expected a supported RSA SubjectPublicKeyInfo PEM public key")]
    Invalid,
}

struct SafePath<'a>(&'a Path);

impl std::fmt::Display for SafePath<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = self.0.to_str().unwrap_or("<non-Unicode path>");
        if text.chars().nth(256).is_none() {
            return write!(f, "{}", text.escape_debug());
        }
        let head = text.char_indices().nth(96).ok_or(std::fmt::Error)?.0;
        let tail = text.char_indices().nth_back(143).ok_or(std::fmt::Error)?.0;
        write!(
            f,
            "{}...{}",
            text[..head].escape_debug(),
            text[tail..].escape_debug()
        )
    }
}

/// A failed CA directory operation, preserving its exact member and root cause.
#[derive(Debug, thiserror::Error)]
pub enum DirectoryError<'a> {
    /// Native member or certificate storage could not be reserved.
    #[error("cannot allocate CA directory snapshot: {0}")]
    Allocation(#[from] TryReserveError),
    /// An enumeration, metadata, open, or read operation failed.
    #[error("ca_dir member {}: {source}", SafePath(.path))]
    Io {
        /// The directory or member which failed.
        path: Cow<'a, Path>,
        /// The original operating-system failure.
        #[source]
        source: io::Error,
    },
    /// A candidate was not a nonempty, valid PEM certificate bundle.
    #[error("ca_dir member {}: {source}", SafePath(.path))]
    Material {
        /// The candidate member which failed.
        path: Cow<'a, Path>,
        /// The non-secret PEM failure.
        #[source]
        source: MaterialError,
    },
    /// A candidate could not be prepared by the actual trust backend.
    #[error("ca_dir member {}: {source}", SafePath(.path))]
    Trust {
        /// The candidate member which failed.
        path: Cow<'a, Path>,
        /// The native trust-material failure.
        #[source]
        source: ConfigError,
    },
    /// Too many candidates or too many bytes.
    #[error("ca_dir exceeds the 1024 file or 32 MiB limit")]
    Limit,
    /// No eligible certificate files were found.
    #[error("ca_dir {} contains no CA certificates", SafePath(.0))]
    Empty(Cow<'a, Path>),
}

fn io_error(path: &Path, source: io::Error) -> DirectoryError<'_> {
    DirectoryError::Io {
        path: Cow::Borrowed(path),
        source,
    }
}

fn candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|suffix| {
            ["pem", "crt", "cer"]
                .iter()
                .any(|expected| suffix.eq_ignore_ascii_case(expected))
        })
}

/// Read an actual regular file, including normal file symlinks.
///
/// The opened object is checked again. This is not a directory sandbox or an
/// atomic filesystem snapshot. Unix nonblocking open also avoids waiting on a
/// FIFO substituted between the initial metadata check and the actual open.
///
/// # Errors
/// Returns IO, allocation or limit failures from the opened source.
pub fn regular_file(path: &Path, remaining: usize) -> Result<Vec<u8>, MaterialReadError> {
    if !fs::metadata(path)?.is_file() {
        return Err(nonregular_material().into());
    }
    let (file, metadata) = open_regular_file(path, "opened material source is not a regular file")?;
    if metadata.len() <= 2048 {
        let mut chunk = Zeroizing::new([0; 2048]);
        read_chunks(file, remaining, &mut chunk[..])
    } else {
        read_opened_file(file, remaining)
    }
}

fn nonregular_material() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "material source must be a regular file",
    )
}

fn read_opened_file(file: File, remaining: usize) -> Result<Vec<u8>, MaterialReadError> {
    let mut chunk = Zeroizing::new([0; 8192]);
    read_chunks(file, remaining, &mut chunk[..])
}

fn read_chunks(
    mut file: File,
    mut remaining: usize,
    chunk: &mut [u8],
) -> Result<Vec<u8>, MaterialReadError> {
    let mut bytes = Zeroizing::new(Vec::new());
    loop {
        let request = remaining.saturating_add(1).min(chunk.len());
        match file.read(&mut chunk[..request]) {
            Ok(0) => return Ok(std::mem::take(&mut *bytes)),
            Ok(length) if length > remaining => return Err(MaterialReadError::Limit),
            Ok(length) => {
                bytes.try_reserve(length)?;
                bytes.extend_from_slice(&chunk[..length]);
                remaining -= length;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Immutable, backend-validated explicit CA material shared across connections.
#[derive(Debug, Clone)]
pub struct PreparedCaRoots(pub(super) Arc<PlatformRoots>);

/// Validate and retain explicit CA material for reuse across connections.
///
/// # Errors
/// Rejects empty or invalid anchors and returns native preparation failures.
pub fn prepare_roots(
    certificates: Vec<CertificateDer<'static>>,
) -> Result<PreparedCaRoots, ConfigError> {
    let mut roots = PlatformRoots::empty()?;
    roots.push_certificates(&certificates)?;
    Ok(PreparedCaRoots(Arc::new(roots)))
}

/// Snapshot eligible direct CA members in native filename order.
///
/// Only ASCII case-insensitive pem/crt/cer extensions are selected. Directories
/// are skipped, including symlinks to directories; regular file symlinks may
/// point outside the selected directory. Every candidate must succeed before a
/// complete result is returned. Later filesystem changes do not alter it.
///
/// # Errors
/// Returns path-specific IO, PEM or trust errors, or Empty for no candidates.
pub fn prepare_directory_roots(path: &Path) -> Result<PreparedCaRoots, DirectoryError<'_>> {
    let mut roots = PlatformRoots::empty().map_err(|source| DirectoryError::Trust {
        path: Cow::Borrowed(path),
        source,
    })?;
    let mut members = Vec::new();
    for entry in fs::read_dir(path).map_err(|error| io_error(path, error))? {
        let member = entry.map_err(|error| io_error(path, error))?.path();
        if !candidate(&member) {
            continue;
        }
        let metadata = match fs::metadata(&member) {
            Ok(metadata) => metadata,
            Err(source) => {
                return Err(DirectoryError::Io {
                    path: Cow::Owned(member),
                    source,
                });
            }
        };
        if metadata.is_dir() {
            continue;
        }
        if members.len() == MEMBER_LIMIT {
            return Err(DirectoryError::Limit);
        }
        members.try_reserve(1)?;
        members.push(member);
    }
    if members.is_empty() {
        return Err(DirectoryError::Empty(Cow::Borrowed(path)));
    }
    members.sort_unstable_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut remaining = CA_LIMIT;
    for member in members {
        let bytes = match regular_file(&member, remaining) {
            Ok(bytes) => bytes,
            Err(MaterialReadError::Allocation(error)) => {
                return Err(DirectoryError::Allocation(error));
            }
            Err(MaterialReadError::Limit) => return Err(DirectoryError::Limit),
            Err(MaterialReadError::Io(source)) => {
                return Err(DirectoryError::Io {
                    path: Cow::Owned(member),
                    source,
                });
            }
            Err(MaterialReadError::Invalid) => {
                return Err(DirectoryError::Material {
                    path: Cow::Owned(member),
                    source: MaterialError::Certificates,
                });
            }
        };
        remaining -= bytes.len();
        let chain = match ca_certificates(&bytes) {
            Ok(chain) => chain,
            Err(MaterialError::Allocation(error)) => return Err(DirectoryError::Allocation(error)),
            Err(source) => {
                return Err(DirectoryError::Material {
                    path: Cow::Owned(member),
                    source,
                });
            }
        };
        match roots.push_certificates(&chain) {
            Ok(()) => (),
            Err(ConfigError::Allocation(error)) => return Err(DirectoryError::Allocation(error)),
            Err(source) => {
                return Err(DirectoryError::Trust {
                    path: Cow::Owned(member),
                    source,
                });
            }
        }
    }
    Ok(PreparedCaRoots(Arc::new(roots)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opened_file_reads_only_one_extra_byte() -> io::Result<()> {
        use std::io::Seek;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/tls-diagnostics/anchors.pem");
        for remaining in [0, 1, 47] {
            let file = File::open(&fixture)?;
            let mut observer = file.try_clone()?;
            assert!(matches!(
                read_opened_file(file, remaining),
                Err(MaterialReadError::Limit)
            ));
            assert_eq!(observer.stream_position()?, remaining as u64 + 1);
        }
        let expected = fs::read(&fixture)?;
        let bytes = read_opened_file(File::open(&fixture)?, expected.len()).unwrap();
        assert_eq!(bytes, expected);
        Ok(())
    }

    #[test]
    fn directory_errors_bound_and_escape_native_paths() {
        let path = format!("{}sensitive-middle{}", "左".repeat(140), "右".repeat(160));
        let path = Cow::Borrowed(Path::new(&path));
        let expected = format!("{}...{}", "左".repeat(96), "右".repeat(144));
        for error in [
            DirectoryError::Empty(path.clone()),
            DirectoryError::Material {
                path: path.clone(),
                source: MaterialError::Certificates,
            },
            DirectoryError::Trust {
                path,
                source: ConfigError::Invalid("invalid trust anchor"),
            },
        ] {
            assert!(error.to_string().contains(&expected));
            assert!(!error.to_string().contains("sensitive-middle"));
        }
    }

    #[test]
    fn suffix_selection_uses_entry_name_and_ascii_case() {
        for path in ["a.pem", "a.CRT", ".hidden.CeR"] {
            assert!(candidate(Path::new(path)));
        }
        for path in ["a", "a.txt", "a.pem.bak", "a.ＰＥＭ"] {
            assert!(!candidate(Path::new(path)));
        }
    }
}
