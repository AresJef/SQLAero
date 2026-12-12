use super::{Codec, WORK_BYTES, WireError};
use std::io;

/// Count a diagnostic prefix on demand without allocating or splitting characters.
pub(super) struct PositionCursor {
    start: usize,
    byte: usize,
    offset: usize,
    characters: usize,
}

impl PositionCursor {
    pub(super) fn new(start: usize, byte: usize) -> Self {
        Self {
            start,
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
            .get(self.start..self.byte)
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

/// Bounded resolution of a time-zone hint's original SQL character offset.
pub struct HintPositionCursor<'template> {
    source: &'template [u8],
    codec: Codec,
    position: PositionCursor,
}

impl<'template> HintPositionCursor<'template> {
    pub(super) fn new(source: &'template [u8], codec: Codec, byte: usize) -> Self {
        Self {
            source,
            codec,
            position: PositionCursor::new(0, byte),
        }
    }

    /// Count characters over at most 256 KiB of encoded SQL. Returns `None`
    /// if more work remains, or the zero-based character offset when complete.
    ///
    /// # Errors
    /// Returns a decoding error if the source prefix is invalid for the codec.
    pub fn advance(&mut self) -> Result<Option<usize>, WireError> {
        let mut budget = WORK_BYTES;
        self.position.advance(self.source, self.codec, &mut budget)
    }
}
