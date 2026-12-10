//! Bounded writes of already qualified native array elements.

use super::{CapacityError, ChunkRef, Consumer, Error, Frame, Options, Range, ScalarRef, Writer};
use sqlaero_transcode::number::{FloatBuffer, IntegerBuffer};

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
        if self.fragment_open()
            || !matches!(self.frames.last(), Some(Frame::Array { .. }))
            || (float && !options.allow_nan)
        {
            for (index, value) in window.clone().zip(chunk.iter().skip(start)) {
                self.write(value, options).map_err(|error| (index, error))?;
            }
            return Ok(());
        }

        // Integer spellings fit in twenty bytes and zmij uses a 24-byte
        // buffer. Include a possible comma for every item.
        let width = if float {
            25
        } else if matches!(chunk, ChunkRef::Bool(_)) {
            6
        } else {
            21
        };
        self.perform(|writer| {
            let additional = window
                .len()
                .checked_mul(width)
                .ok_or(CapacityError::Limit {
                    required: usize::MAX,
                    limit: usize::MAX,
                })?;
            writer.reserve(additional)?;
            let comma = writer.value_delimiter()?;
            let mut output = ArrayTokens {
                output: &mut writer.output,
                comma,
            };
            let mut integer = IntegerBuffer::new();
            match chunk {
                ChunkRef::I64(values) => {
                    for &value in &values[window] {
                        output.push(integer.format(value));
                    }
                }
                ChunkRef::U64(values) => {
                    for &value in &values[window] {
                        output.push(integer.format(value));
                    }
                }
                ChunkRef::Bool(values) => {
                    for &value in &values[window] {
                        output.push(if value { "true" } else { "false" });
                    }
                }
                _ => {
                    let mut floats = FloatBuffer::new();
                    for value in chunk.iter().skip(start).take(window.len()) {
                        output.push(match value {
                            ScalarRef::Signed(value) => integer.format(value),
                            ScalarRef::Unsigned(value) => integer.format(value),
                            ScalarRef::Float(value) => {
                                Self::float_text(&mut floats, value, options)?
                            }
                            ScalarRef::Null => "null",
                            _ => return Err(Error::State("unexpected native chunk value")),
                        });
                    }
                }
            }
            Ok(())
        })
        .map_err(|error| (start, error))
    }
}

struct ArrayTokens<'a> {
    output: &'a mut String,
    comma: bool,
}

impl ArrayTokens<'_> {
    fn push(&mut self, token: &str) {
        if self.comma {
            self.output.push(',');
        }
        self.comma = true;
        self.output.push_str(token);
    }
}
