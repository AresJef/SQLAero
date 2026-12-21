//! Native transport preparation and I/O, without Python objects.

pub mod channel;
pub mod compression;
pub mod deadline;
pub mod socket;
pub mod tls;

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::Path;

/// Open read-only and validate the opened object before reading from it.
/// Unix nonblocking open avoids waiting on a FIFO before type validation.
/// The caller owns any path precheck and its purpose-specific diagnostics.
pub(crate) fn open_regular_file(
    path: &Path,
    nonregular: &'static str,
) -> io::Result<(File, Metadata)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, nonregular));
    }
    Ok((file, metadata))
}
pub mod asynchronous;
