use super::{Codec, WORK_BYTES, WireError};
use std::io;

/// Count a diagnostic prefix on demand without allocating or splitting characters.
pub(super) struct PositionCursor {
    byte: usize,
    offset: usize,
    characters: usize,
}

impl PositionCursor {
    pub(super) fn new(byte: usize) -> Self {
        Self {
            byte,
            offset: 0,
            characters: 0,
        }
    }

    pub(super) fn advance(
        &mut self,
        source: &[u8],
        codec: Codec,
        budget: &mut usize,
    ) -> Result<Option<usize>, WireError> {
        let prefix = source
            .get(..self.byte)
            .ok_or(WireError::Malformed("SQL position lies outside the source"))?;
        let start = self.offset;
        let boundary = start.saturating_add(*budget).min(prefix.len());
        while self.offset < boundary {
            // A MySQL character can occupy up to four bytes. Near a work
            // boundary, defer any character that does not fit this step.
            if boundary < prefix.len()
                && boundary - self.offset < 4
                && codec.encoded_width(&prefix[self.offset..]) > boundary - self.offset
            {
                break;
            }
            let (_, end) = codec.decode_point(prefix, self.offset).map_err(|error| {
                WireError::Decode(io::Error::new(io::ErrorKind::InvalidData, error))
            })?;
            self.offset = end;
            self.characters += 1;
        }
        *budget -= self.offset - start;
        Ok((self.offset == prefix.len()).then_some(self.characters))
    }
}

pub(super) fn source_position(
    source: &[u8],
    codec: Codec,
    byte: usize,
) -> Result<usize, WireError> {
    let mut cursor = PositionCursor::new(byte);
    loop {
        let mut budget = WORK_BYTES;
        if let Some(characters) = cursor.advance(source, codec, &mut budget)? {
            return Ok(characters);
        }
    }
}
