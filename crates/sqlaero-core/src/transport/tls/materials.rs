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

/// A failed CA directory operation, preserving its exact member and root cause.
#[derive(Debug, thiserror::Error)]
pub enum DirectoryError<'a> {
    /// Native member or certificate storage could not be reserved.
    #[error("cannot allocate CA directory snapshot: {0}")]
    Allocation(#[from] TryReserveError),
    /// An enumeration, metadata, open, or read operation failed.
    #[error("ca_dir member {path:?}: {source}")]
    Io {
        /// The directory or member which failed.
        path: Cow<'a, Path>,
        /// The original operating-system failure.
        #[source]
        source: io::Error,
    },
    /// A candidate was not a nonempty, valid PEM certificate bundle.
    #[error("ca_dir member {path:?}: {source}")]
    Material {
        /// The candidate member which failed.
        path: Cow<'a, Path>,
        /// The non-secret PEM failure.
        #[source]
        source: MaterialError,
    },
    /// A candidate could not be prepared by the actual trust backend.
    #[error("ca_dir member {path:?}: {source}")]
    Trust {
        /// The candidate member which failed.
        path: Cow<'a, Path>,
        /// The native trust-material failure.
        #[source]
        source: ConfigError,
    },
    /// No eligible certificate files were found.
    #[error("ca_dir {0:?} contains no CA certificates")]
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
/// Returns the original IO error, or InvalidInput for nonregular objects.
pub fn regular_file(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::metadata(path)?.is_file() {
        return Err(nonregular_material());
    }
    let (file, _) = open_regular_file(path, "opened material source is not a regular file")?;
    read_opened_file(file)
}

fn nonregular_material() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "material source must be a regular file",
    )
}

fn read_opened_file(mut file: File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(length) => {
                bytes
                    .try_reserve(length)
                    .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
                bytes.extend_from_slice(&chunk[..length]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error),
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
        members.try_reserve(1)?;
        members.push(member);
    }
    members.sort_unstable_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut found = false;
    for member in members {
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
        let bytes = match if metadata.is_file() {
            open_regular_file(&member, "opened material source is not a regular file")
                .and_then(|(file, _)| read_opened_file(file))
        } else {
            Err(nonregular_material())
        } {
            Ok(bytes) => bytes,
            Err(source) => {
                return Err(DirectoryError::Io {
                    path: Cow::Owned(member),
                    source,
                });
            }
        };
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
        found = true;
    }
    if !found {
        return Err(DirectoryError::Empty(Cow::Borrowed(path)));
    }
    Ok(PreparedCaRoots(Arc::new(roots)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
