use super::{Codec, WireError};
use std::io;

/// Count a diagnostic prefix only on demand, without transcoding its text.
pub(super) fn source_position(
    source: &[u8],
    codec: Codec,
    byte: usize,
) -> Result<usize, WireError> {
    let prefix = source
        .get(..byte)
        .ok_or(WireError::Malformed("SQL position lies outside the source"))?;
    let mut offset = 0;
    let mut characters = 0;
    while offset < prefix.len() {
        let (_, end) = codec.decode_point(prefix, offset).map_err(|error| {
            WireError::Decode(io::Error::new(io::ErrorKind::InvalidData, error))
        })?;
        offset = end;
        characters += 1;
    }
    Ok(characters)
}
