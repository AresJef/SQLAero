//! Bounded writes of already qualified native array elements.

use super::{CapacityError, ChunkRef, Error, Frame, Options, Range, Writer};
use sqlaero_transcode::number::{FloatBuffer, Integer, IntegerBuffer};

impl Writer {
    pub(super) fn float_text<'a>(
        buffer: &'a mut FloatBuffer,
        value: f64,
        options: &Options,
    ) -> Result<&'a str, Error> {
        match buffer.format(value) {
            Some(text) => Ok(text),
            None if options.allow_nan => Ok("null"),
            None => Err(Error::NonFinite),
        }
    }

    /// Write a native chunk window, returning the original chunk index on failure.
    /// The caller can keep its control checks at the existing source positions.
    /// # Errors
    /// Reports the first failing position and poisons the document on failure.
    pub fn write_chunk_window(
        &mut self,
        chunk: ChunkRef<'_>,
        window: Range<usize>,
        options: &Options,
    ) -> Result<(), (usize, Error)> {
        let start = window.start;
        if start > window.end || window.end > chunk.len() {
            self.failed = true;
            return Err((start, Error::State("invalid chunk window")));
        }
        if window.is_empty() {
            return Ok(());
        }

        let float = matches!(chunk, ChunkRef::F64(_) | ChunkRef::MaskedF64(_));
        let bulk = self.limit.is_none()
            && !self.fragment_open()
            && matches!(self.frames.last(), Some(Frame::Array { .. }))
            && (!float || options.allow_nan);
        let mut index = start;
        self.perform(|writer| {
            let comma = if bulk {
                // Integer spellings fit in twenty bytes and zmij uses a
                // 24-byte buffer. Allow a comma for every item.
                let width = match chunk {
                    ChunkRef::F64(_) | ChunkRef::MaskedF64(_) => 25,
                    ChunkRef::Bool(_) | ChunkRef::MaskedBool(_) => 6,
                    ChunkRef::I64(_)
                    | ChunkRef::U64(_)
                    | ChunkRef::Range(_)
                    | ChunkRef::MaskedI64(_)
                    | ChunkRef::MaskedU64(_) => 21,
                };
                let additional = window
                    .len()
                    .checked_mul(width)
                    .ok_or(CapacityError::Limit {
                        required: usize::MAX,
                        limit: usize::MAX,
                    })?;
                writer.reserve(additional)?;
                Some(writer.value_delimiter()?)
            } else {
                None
            };
            let mut output = ChunkTokens {
                writer,
                comma,
                index: &mut index,
            };
            let len = window.len();
            match chunk {
                ChunkRef::I64(values) => output.integers(values[window].iter().copied().map(Some)),
                ChunkRef::U64(values) => output.integers(values[window].iter().copied().map(Some)),
                ChunkRef::F64(values) => {
                    output.floats(values[window].iter().copied().map(Some), options)
                }
                ChunkRef::Bool(values) => output.booleans(values[window].iter().copied().map(Some)),
                ChunkRef::Range(range) => {
                    let (first, step, _) = range.parts();
                    // The checked range guarantees that every selected value fits.
                    let mut value = first.wrapping_add(step.wrapping_mul(start as i64));
                    output.integers((0..len).map(|_| {
                        let current = value;
                        value = value.wrapping_add(step);
                        Some(current)
                    }))
                }
                ChunkRef::MaskedI64(slice) => output.integers(slice.iter().skip(start).take(len)),
                ChunkRef::MaskedU64(slice) => output.integers(slice.iter().skip(start).take(len)),
                ChunkRef::MaskedF64(slice) => {
                    output.floats(slice.iter().skip(start).take(len), options)
                }
                ChunkRef::MaskedBool(slice) => output.booleans(slice.iter().skip(start).take(len)),
            }
        })
        .map_err(|error| (index, error))
    }
}

struct ChunkTokens<'a> {
    writer: &'a mut Writer,
    comma: Option<bool>,
    index: &'a mut usize,
}

impl ChunkTokens<'_> {
    #[inline]
    fn integers<T: Integer>(
        &mut self,
        values: impl Iterator<Item = Option<T>>,
    ) -> Result<(), Error> {
        self.write(values, IntegerBuffer::new(), |buffer, value| {
            Ok(buffer.format(value))
        })
    }

    fn floats(
        &mut self,
        values: impl Iterator<Item = Option<f64>>,
        options: &Options,
    ) -> Result<(), Error> {
        self.write(values, FloatBuffer::new(), |buffer, value| {
            Writer::float_text(buffer, value, options)
        })
    }

    fn booleans(&mut self, values: impl Iterator<Item = Option<bool>>) -> Result<(), Error> {
        self.write(values, (), |_, value| {
            Ok(if value { "true" } else { "false" })
        })
    }

    #[inline]
    fn write<T, B>(
        &mut self,
        values: impl Iterator<Item = Option<T>>,
        mut buffer: B,
        mut format: impl for<'a> FnMut(&'a mut B, T) -> Result<&'a str, Error>,
    ) -> Result<(), Error> {
        if let Some(mut comma) = self.comma {
            let output = &mut self.writer.output;
            for value in values {
                let text = value.map_or(Ok("null"), |value| format(&mut buffer, value))?;
                if comma {
                    output.push(',');
                }
                comma = true;
                output.push_str(text);
            }
        } else {
            // Preserve scalar state checks and exact token reservations for
            // strict floats and for chunks outside an open array.
            for value in values {
                let comma = self.writer.value_delimiter()?;
                let text = value.map_or(Ok("null"), |value| format(&mut buffer, value))?;
                Writer::append_token(&mut self.writer.output, text, comma, self.writer.limit)?;
                *self.index += 1;
            }
        }
        Ok(())
    }
}
