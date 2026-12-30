use super::{Fragment, Template, WORK_BYTES, writer};
use crate::protocol::framing::WireError;
use std::ops::Range;

impl Template {
    /// Start bounded native PREPARE assembly from the same lexical edits.
    /// Only actual value pieces become question marks; fixed bytes and quoted
    /// percent/question text are never scanned again.
    ///
    /// # Errors
    /// Returns a command-byte capacity or native allocation failure.
    pub fn prepare_request(&self, limit: usize) -> Result<PrepareWriter<'_>, WireError> {
        let mut output = Vec::new();
        writer::append(&mut output, &[0x16], limit)?;
        Ok(PrepareWriter {
            template: self,
            piece: 0,
            offset: 0,
            output,
            limit,
            finished: false,
            bound: true,
        })
    }

    /// Preserve the original SQL source for an omitted-arguments PREPARE.
    /// This uses the same bounded writer, without percent edits or parameter
    /// consumption. The caller still applies the prepared raw-marker guard.
    ///
    /// # Errors
    /// Returns command-byte capacity or native allocation failure.
    pub fn prepare_unbound_request(&self, limit: usize) -> Result<PrepareWriter<'_>, WireError> {
        let mut writer = self.prepare_request(limit)?;
        writer.bound = false;
        Ok(writer)
    }

    /// Start reading this template in bounded text-assembly steps.
    #[must_use]
    pub fn text_cursor(&self) -> TextCursor<'_> {
        TextCursor {
            template: self,
            range: 0..self.len(),
            piece: 0,
            offset: 0,
        }
    }

    /// Start reading a selected source range without visiting preceding pieces.
    /// Range endpoints use the same encoded offsets as `append_range_until_slot`.
    #[must_use]
    pub fn range_cursor(&self, range: Range<usize>) -> TextCursor<'_> {
        let piece = self.pieces.partition_point(|piece| match piece.view() {
            Fragment::Bytes(bytes) => bytes.end <= range.start,
            Fragment::Value(offset) => offset < range.start,
        });
        TextCursor {
            template: self,
            range,
            piece,
            offset: 0,
        }
    }

    /// Append fixed bytes through the next position, or the end of the template.
    /// The caller writes one complete value directly into this same request
    /// before calling again. The cursor is local to one row, never shared.
    ///
    /// # Errors
    /// Returns the actual final request-bound or native allocation failure.
    #[inline]
    pub fn append_until_slot(
        &self,
        cursor: &mut usize,
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<Option<usize>, WireError> {
        while let Some(piece) = self.pieces.get(*cursor) {
            *cursor += 1;
            match piece.view() {
                Fragment::Bytes(bytes) => append_fixed(output, &self.source[bytes], limit)?,
                Fragment::Value(offset) => return Ok(Some(offset)),
            }
        }
        Ok(None)
    }

    /// Append a selected source range through its next binding position.
    /// Percent normalization is shared with ordinary positional execution.
    ///
    /// # Errors
    /// Returns a request-bound or allocation failure.
    pub fn append_range_until_slot(
        &self,
        range: &Range<usize>,
        cursor: &mut usize,
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<Option<usize>, WireError> {
        while let Some(piece) = self.pieces.get(*cursor) {
            *cursor += 1;
            match piece.view() {
                Fragment::Bytes(bytes) => {
                    let start = bytes.start.max(range.start);
                    let end = bytes.end.min(range.end);
                    if start < end {
                        append_fixed(output, &self.source[start..end], limit)?;
                    }
                    // Pieces follow source order. Preserve the exhausted cursor
                    // even when the normalized suffix has many more pieces.
                    if bytes.end >= range.end {
                        *cursor = self.pieces.len();
                        return Ok(None);
                    }
                }
                Fragment::Value(offset) if range.contains(&offset) => return Ok(Some(offset)),
                Fragment::Value(_) => (),
            }
        }
        Ok(None)
    }
}

#[inline]
fn append_fixed(output: &mut Vec<u8>, fixed: &[u8], limit: usize) -> Result<(), WireError> {
    if let [byte] = fixed {
        writer::byte(output, *byte, limit)?;
    } else {
        writer::append(output, fixed, limit)?;
    }
    Ok(())
}

/// The next boundary reached by bounded text assembly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextStep {
    /// The work budget was used. The host may checkpoint before resuming.
    Pending,
    /// The original encoded offset of the slot the caller must fill next.
    Slot(usize),
    /// The cursor has reached the end of its source range.
    Done,
}

/// Resumable position within a template's fixed text and binding slots.
pub struct TextCursor<'template> {
    template: &'template Template,
    range: Range<usize>,
    piece: usize,
    offset: usize,
}

impl TextCursor<'_> {
    /// Copy at most 256 KiB or return at the next binding slot. Keep the same
    /// output and limit across steps, and fill a slot only after `Slot`.
    /// Partial bytes remain in the unsent output if the caller stops.
    ///
    /// # Errors
    /// Returns a request-bound or allocation failure. Discard the unsent output
    /// on error. A fixed piece is checked as a whole before its first copy.
    pub fn advance(&mut self, output: &mut Vec<u8>, limit: usize) -> Result<TextStep, WireError> {
        self.advance_with_budget(output, limit, WORK_BYTES)
    }

    /// Continue with the unused byte budget from a previous fixed fragment.
    pub(in crate::bind) fn advance_with_budget(
        &mut self,
        output: &mut Vec<u8>,
        limit: usize,
        mut remaining: usize,
    ) -> Result<TextStep, WireError> {
        if self.range.is_empty() {
            return Ok(TextStep::Done);
        }
        while let Some(piece) = self.template.pieces.get(self.piece) {
            match piece.view() {
                Fragment::Value(offset) => {
                    if offset >= self.range.end {
                        return Ok(TextStep::Done);
                    }
                    self.piece += 1;
                    return Ok(TextStep::Slot(offset));
                }
                Fragment::Bytes(bytes) => {
                    let start = bytes.start.max(self.range.start) + self.offset;
                    let end = bytes.end.min(self.range.end);
                    if start >= end {
                        return Ok(TextStep::Done);
                    }
                    let length = end - start;
                    if length > remaining {
                        if self.offset == 0 {
                            writer::reserve(output, length, limit)?;
                        }
                        writer::append(
                            output,
                            &self.template.source[start..start + remaining],
                            limit,
                        )?;
                        self.offset += remaining;
                        return Ok(TextStep::Pending);
                    }
                    append_fixed(output, &self.template.source[start..end], limit)?;
                    remaining -= length;
                    self.piece += 1;
                    self.offset = 0;
                    if end == self.range.end {
                        return Ok(TextStep::Done);
                    }
                    if remaining == 0 {
                        return Ok(TextStep::Pending);
                    }
                }
            }
        }
        Ok(TextStep::Done)
    }
}

/// Bounded native template mapping. The host checks signals/deadlines between
/// advances, and receives one owned complete COM_STMT_PREPARE request at end.
pub struct PrepareWriter<'template> {
    template: &'template Template,
    piece: usize,
    offset: usize,
    output: Vec<u8>,
    limit: usize,
    finished: bool,
    bound: bool,
}
impl PrepareWriter<'_> {
    /// Copy at most 256 KiB of final bytes without exposing a partial request.
    /// Byte copies may stop within a character because all bytes remain owned
    /// and are not decoded or sent until the complete mapping is returned.
    ///
    /// # Errors
    /// Returns a consumed-job, complete request capacity or allocation failure.
    pub fn advance(&mut self) -> Result<Option<Vec<u8>>, WireError> {
        if self.finished {
            return Err(WireError::Malformed("prepare writer already consumed"));
        }
        let result = self.advance_inner();
        if result.is_err() {
            self.finished = true;
        }
        result
    }
    fn advance_inner(&mut self) -> Result<Option<Vec<u8>>, WireError> {
        let mut work = 0;
        while work < WORK_BYTES {
            let next = if self.bound {
                self.template.pieces.get(self.piece).map(super::Piece::view)
            } else if self.piece == 0 && !self.template.is_empty() {
                Some(Fragment::Bytes(0..self.template.len()))
            } else {
                None
            };
            let Some(piece) = next else {
                self.finished = true;
                return Ok(Some(std::mem::take(&mut self.output)));
            };
            match piece {
                Fragment::Value(_) => {
                    writer::append(&mut self.output, b"?", self.limit)?;
                    self.piece += 1;
                    work += 1;
                }
                Fragment::Bytes(range) => {
                    let start = range.start + self.offset;
                    let end = range.end.min(start.saturating_add(WORK_BYTES - work));
                    writer::append(
                        &mut self.output,
                        &self.template.source[start..end],
                        self.limit,
                    )?;
                    work += end - start;
                    if end == range.end {
                        self.piece += 1;
                        self.offset = 0;
                    } else {
                        self.offset += end - start;
                    }
                }
            }
        }
        let pieces = if self.bound {
            self.template.pieces.len()
        } else {
            1
        };
        if self.piece == pieces {
            self.finished = true;
            Ok(Some(std::mem::take(&mut self.output)))
        } else {
            Ok(None)
        }
    }
}
