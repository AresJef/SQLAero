//! Borrowed single-value semantics shared by text and binary request writers.
//!
//! Escape owns Python/provider recognition. A sink receives native values only;
//! it may consume a borrowed slice during this call but must own any bytes kept
//! afterwards. This is not a batch value tree or an escaped-SQL representation.

use super::Context;
use super::scalar::{self, ScalarError};
use super::temporal::MysqlTemporal;
use super::{temporal, writer};
use crate::charset::codec::CodecError;
use crate::protocol::framing::WireError;

use sqlaero_transcode::number::{FloatBuffer, Integer, IntegerBuffer};
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef};
use std::ops::Range;

const DICTIONARY_ENTRIES: usize = 64;

struct DictionaryEntry {
    id: DictionaryId,
    index: usize,
    charset: &'static str,
    no_backslash: bool,
    bytes: Range<usize>,
}

/// Native text writing failure, retaining the original typed source.
#[derive(Debug, thiserror::Error)]
pub enum ValueError {
    /// An aware source requires an authoritatively confirmed UTC session.
    #[error(
        "aware datetime requires a reliably confirmed UTC MySQL session; time_zone is non-UTC or unknown"
    )]
    UtcRequired,
    /// Explicitly offset calendar facts cannot be interpreted accurately.
    #[error("invalid calendar components with UTC offset: {0}")]
    Calendar(#[source] ScalarError),
    /// The scalar cannot satisfy the exact common value policy.
    #[error(transparent)]
    Scalar(#[from] ScalarError),
    /// The selected client encoding cannot represent the actual text.
    #[error(transparent)]
    Encoding(#[from] CodecError),
    /// The destination exceeds its limit or cannot allocate.
    #[error(transparent)]
    Wire(#[from] WireError),
}

/// Direct text destination. It reuses the established scalar/codec writers and
/// never creates a Python SQL object or retains a borrowed source value.
pub struct TextSink<'a> {
    output: &'a mut Vec<u8>,
    integer: Option<scalar::ExactInteger>,
    dictionary: Vec<DictionaryEntry>,
}

impl<'a> TextSink<'a> {
    /// Borrow the actual current request buffer, rather than a batch value tree.
    pub fn new(output: &'a mut Vec<u8>) -> Self {
        Self {
            output,
            integer: None,
            dictionary: Vec::new(),
        }
    }

    fn ready(&self) -> Result<(), ValueError> {
        if self.integer.is_some() {
            return Err(WireError::Malformed("integer is still active").into());
        }
        Ok(())
    }
    /// Write a complete scalar directly, with no active fragmented value.
    ///
    /// # Errors
    /// Returns the same encoding, value-policy or buffer failure as the text sink.
    #[inline(always)]
    pub fn write_value(
        output: &mut Vec<u8>,
        value: ScalarRef<'_>,
        context: &Context,
    ) -> Result<(), ValueError> {
        let limit = context.limit;
        match value {
            ScalarRef::Null => writer::append(output, b"NULL", limit)?,
            ScalarRef::Boolean(value) => {
                writer::append(output, if value { b"1" } else { b"0" }, limit)?
            }
            ScalarRef::Signed(value) => scalar::integer(output, value, limit)?,
            ScalarRef::Unsigned(value) => scalar::integer(output, value, limit)?,
            ScalarRef::Uuid(value) => context.codec.literal(
                sqlaero_transcode::identifier::UuidText::new(value).as_str(),
                output,
                context.no_backslash_escapes,
                limit,
            )?,
            ScalarRef::Float(value) => scalar::float(output, value, limit)?,
            ScalarRef::Decimal {
                negative,
                digits,
                exponent,
            } => scalar::decimal(output, negative, digits, exponent, limit)?,
            ScalarRef::Text(value) => {
                context
                    .codec
                    .literal(value, output, context.no_backslash_escapes, limit)?
            }
            ScalarRef::Bytes(value) => writer::binary(output, value, limit)?,
            ScalarRef::Date(date) => scalar::date_time(output, date, None, limit)?,
            ScalarRef::Datetime {
                date,
                clock,
                offset_micros,
            } => {
                let (date, clock) = mysql_datetime(date, clock, offset_micros, context)?;
                scalar::date_time(output, date, Some(clock), limit)?
            }
            ScalarRef::Time { clock, .. } => scalar::time(output, clock, limit)?,
            ScalarRef::Duration(value) => scalar::duration(output, value, limit)?,
            ScalarRef::Ticks {
                value,
                unit,
                multiplier,
                kind,
            } => temporal::write(output, value, unit, multiplier, kind, limit)?,
            ScalarRef::UtcTicks {
                value,
                unit,
                multiplier,
                ..
            } => {
                if !context.utc_confirmed {
                    return Err(ValueError::UtcRequired);
                }
                temporal::write(
                    output,
                    value,
                    unit,
                    multiplier,
                    sqlaero_transcode::temporal::TimeKind::DateTime,
                    limit,
                )?;
            }
            ScalarRef::ClockTicks {
                value,
                unit,
                multiplier,
            } => temporal::write_clock(output, value, unit, multiplier, limit)?,
            ScalarRef::DateDays(value) => temporal::write_date(output, value, limit)?,
            ScalarRef::CalendarComponents {
                parts,
                offset_seconds,
            } => {
                if let Some(value) = mysql_components(*parts, offset_seconds, context)? {
                    value.write_literal(output, limit)?;
                } else {
                    temporal::write_components(output, *parts, limit)?;
                }
            }
        }
        Ok(())
    }
}

impl TextSink<'_> {
    /// Append a bounded native vector block with its caller-selected separator.
    /// The caller owns row delimiters and may retry scalar writes if the
    /// conservative bound does not fit. A false result leaves bytes unchanged.
    pub fn try_write_vector_chunk(
        output: &mut Vec<u8>,
        chunk: ChunkRef<'_>,
        leading_comma: bool,
        limit: usize,
    ) -> bool {
        Self::try_chunk::<true>(output, chunk, leading_comma, limit)
    }

    fn try_chunk<const SEPARATE: bool>(
        output: &mut Vec<u8>,
        chunk: ChunkRef<'_>,
        mut comma: bool,
        limit: usize,
    ) -> bool {
        let width = match chunk {
            ChunkRef::Bool(_) => 1,
            ChunkRef::F64(_) | ChunkRef::MaskedF64(_) => scalar::FLOAT_SQL_MAX,
            _ => 20, // i64 with sign, u64, and NULL all fit.
        };
        let Some(size) = chunk.len().checked_mul(width + usize::from(SEPARATE)) else {
            return false;
        };
        if writer::reserve(output, size, limit).is_err() {
            return false;
        }
        let mut separator = |output: &mut Vec<u8>| {
            if SEPARATE {
                if comma {
                    output.push(b',');
                }
                comma = true;
            }
        };
        match chunk {
            ChunkRef::I64(values) => {
                chunk_integers(output, values.iter().copied().map(Some), separator)
            }
            ChunkRef::U64(values) => {
                chunk_integers(output, values.iter().copied().map(Some), separator)
            }
            ChunkRef::Bool(values) => {
                for &value in values {
                    separator(output);
                    output.push(b'0' + u8::from(value));
                }
            }
            ChunkRef::F64(values) => {
                chunk_floats(output, values.iter().copied().map(Some), separator)
            }
            ChunkRef::Range(range) => {
                let (mut value, step, len) = range.parts();
                chunk_integers(
                    output,
                    (0..len).map(|_| {
                        let current = value;
                        value = value.wrapping_add(step);
                        Some(current)
                    }),
                    separator,
                );
            }
            ChunkRef::MaskedI64(slice) => chunk_integers(output, valid_values(slice), separator),
            ChunkRef::MaskedU64(slice) => chunk_integers(output, valid_values(slice), separator),
            ChunkRef::MaskedF64(slice) => chunk_floats(output, valid_values(slice), separator),
        }
        true
    }
}

fn valid_values<T: Copy>(
    slice: sqlaero_transcode::value::MaskedSlice<'_, T>,
) -> impl Iterator<Item = Option<T>> {
    let (values, validity) = slice.parts();
    values.iter().enumerate().map(move |(index, value)| {
        if validity.is_valid(index) {
            Some(*value)
        } else {
            None
        }
    })
}

fn chunk_integers<T: Integer>(
    output: &mut Vec<u8>,
    values: impl Iterator<Item = Option<T>>,
    mut separator: impl FnMut(&mut Vec<u8>),
) {
    let mut integer = IntegerBuffer::new();
    for value in values {
        separator(output);
        let text = match value {
            Some(value) => integer.format(value).as_bytes(),
            None => b"NULL",
        };
        output.extend_from_slice(text);
    }
}

fn chunk_floats(
    output: &mut Vec<u8>,
    values: impl Iterator<Item = Option<f64>>,
    mut separator: impl FnMut(&mut Vec<u8>),
) {
    let mut float = FloatBuffer::new();
    for value in values {
        separator(output);
        let (text, suffix) = scalar::float_parts(&mut float, value.unwrap_or(f64::NAN));
        output.extend_from_slice(text);
        output.extend_from_slice(suffix);
    }
}

impl Consumer for TextSink<'_> {
    type Context = Context;
    type Error = ValueError;

    #[inline(always)]
    fn write(&mut self, value: ScalarRef<'_>, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        Self::write_value(self.output, value, context)
    }

    fn write_chunk(&mut self, chunk: ChunkRef<'_>, context: &Context) -> Result<(), ValueError> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.ready()?;
        if !Self::try_chunk::<false>(self.output, chunk, false, context.limit) {
            // At the packet boundary use exact scalar widths, retaining the
            // first failing value and prefix.
            for value in chunk.iter() {
                Self::write_value(self.output, value, context)?;
            }
        }
        Ok(())
    }

    fn write_dict_cached(
        &mut self,
        id: DictionaryId,
        index: usize,
        context: &Context,
    ) -> Result<bool, ValueError> {
        let key = (
            id,
            index,
            context.codec.name(),
            context.no_backslash_escapes,
        );
        let Ok(entry) = self.dictionary.binary_search_by_key(&key, |entry| {
            (entry.id, entry.index, entry.charset, entry.no_backslash)
        }) else {
            return Ok(false);
        };
        self.ready()?;
        let bytes = self.dictionary[entry].bytes.clone();
        // Close to the limit, let the codec reproduce its original first
        // failing write using the source text.
        if bytes.len() > context.limit.saturating_sub(self.output.len()) {
            return Ok(false);
        }
        writer::reserve(self.output, bytes.len(), context.limit)?;
        self.output.extend_from_within(bytes);
        Ok(true)
    }

    fn write_dict_text(
        &mut self,
        id: DictionaryId,
        index: usize,
        text: &str,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.ready()?;
        let start = self.output.len();
        Self::write_value(self.output, ScalarRef::Text(text), context)?;
        if self.dictionary.len() < DICTIONARY_ENTRIES && self.dictionary.try_reserve(1).is_ok() {
            let key = (
                id,
                index,
                context.codec.name(),
                context.no_backslash_escapes,
            );
            if let Err(position) = self.dictionary.binary_search_by_key(&key, |entry| {
                (entry.id, entry.index, entry.charset, entry.no_backslash)
            }) {
                // The sink exclusively borrows this request. Appended bytes
                // may move on reallocation, but offsets remain valid.
                self.dictionary.insert(
                    position,
                    DictionaryEntry {
                        id,
                        index,
                        charset: key.2,
                        no_backslash: key.3,
                        bytes: start..self.output.len(),
                    },
                );
            }
        }
        Ok(())
    }

    fn integer_start(
        &mut self,
        negative: bool,
        bit_len: Option<usize>,
        _: &Context,
    ) -> Result<(), ValueError> {
        self.ready()?;
        self.integer = Some(scalar::ExactInteger::new(negative, bit_len)?);
        Ok(())
    }

    fn integer_fragment(&mut self, ascii: &str, _: &Context) -> Result<(), ValueError> {
        let mut integer = self.integer.take().ok_or(WireError::Malformed(
            "integer fragment has no active integer",
        ))?;
        integer.push(ascii)?;
        self.integer = Some(integer);
        Ok(())
    }

    fn integer_end(&mut self, context: &Context) -> Result<(), ValueError> {
        let integer = self
            .integer
            .take()
            .ok_or(WireError::Malformed("integer end has no active integer"))?;
        writer::append(self.output, integer.finish()?.as_bytes(), context.limit)?;
        Ok(())
    }

    fn decimal_start(
        &mut self,
        header: sqlaero_transcode::decimal::Header,
        context: &Context,
    ) -> Result<Option<sqlaero_transcode::decimal::Layout>, ValueError> {
        self.ready()?;
        if header.category().is_some() {
            writer::append(self.output, b"NULL", context.limit)?;
            return Ok(None);
        }
        let layout = scalar::decimal_layout(header)?;
        let required = self.output.len().saturating_add(layout.len());
        if required > context.limit {
            return Err(WireError::Limit {
                required,
                limit: context.limit,
            }
            .into());
        }
        Ok(Some(layout))
    }
    fn decimal_fragment(&mut self, ascii: &str, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        writer::append(self.output, ascii.as_bytes(), context.limit)?;
        Ok(())
    }
    fn decimal_end(&mut self, _: &Context) -> Result<(), ValueError> {
        self.ready()?;
        Ok(())
    }

    fn text_start(&mut self, _: Option<usize>, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        writer::append(self.output, b"'", context.limit)?;
        Ok(())
    }
    fn text_fragment(&mut self, text: &str, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        context.codec.literal_fragment(
            text,
            self.output,
            context.no_backslash_escapes,
            context.limit,
        )?;
        Ok(())
    }
    fn text_end(&mut self, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        writer::append(self.output, b"'", context.limit)?;
        Ok(())
    }
    fn bytes_start(&mut self, length: usize, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        writer::binary_start(self.output, length, context.limit)?;
        Ok(())
    }
    fn bytes_fragment(&mut self, bytes: &[u8], context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        writer::binary_fragment(self.output, bytes, context.limit)?;
        Ok(())
    }
    fn bytes_end(&mut self, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        writer::binary_end(self.output, context.limit)?;
        Ok(())
    }
}

/// Apply only the MySQL target's session and UTC policy to complete source facts.
/// # Errors
/// Rejects an unknown/non-UTC session or an invalid actual offset.
pub(crate) fn mysql_datetime(
    date: scalar::Date,
    clock: scalar::Clock,
    offset_micros: Option<i128>,
    context: &Context,
) -> Result<(scalar::Date, scalar::Clock), ValueError> {
    match offset_micros {
        Some(_) if !context.utc_confirmed => Err(ValueError::UtcRequired),
        Some(offset) => Ok(scalar::utc(date, clock, offset)?),
        None => Ok((date, clock)),
    }
}

/// A missing offset preserves server-owned calendar validation. An explicit
/// offset, including zero, requires an accurate calendar and the UTC session.
pub(crate) fn mysql_components(
    parts: [&[u8]; 6],
    offset_seconds: Option<i32>,
    context: &Context,
) -> Result<Option<temporal::Temporal>, ValueError> {
    match offset_seconds {
        None => Ok(None),
        Some(_) if !context.utc_confirmed => Err(ValueError::UtcRequired),
        Some(offset) => temporal::components_utc(parts, offset)
            .map(Some)
            .map_err(ValueError::Calendar),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charset::codec::Codec;

    fn context() -> Context {
        Context {
            codec: Codec::new(crate::charset::resolve(None, None).unwrap().charset),
            no_backslash_escapes: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: 4096,
        }
    }

    #[test]
    fn text_sink_reuses_exact_numeric_and_escaping_semantics() {
        let context = context();
        let mut text = Vec::new();
        for (value, expected) in [
            (ScalarRef::Signed(-17), b"-17".as_slice()),
            (ScalarRef::Unsigned(u64::MAX), b"18446744073709551615"),
            (ScalarRef::Float(-0.0), b"-0.0e0"),
            (ScalarRef::Float(f64::INFINITY), b"NULL"),
            (ScalarRef::Text("O'Reilly"), b"'O\\'Reilly'"),
            (
                ScalarRef::Decimal {
                    negative: false,
                    digits: sqlaero_transcode::decimal::Digits::Ascii(b"12345", b""),
                    exponent: -3,
                },
                b"12.345",
            ),
        ] {
            text.clear();
            TextSink::new(&mut text).write(value, &context).unwrap();
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn fragmented_integer_writes_only_a_complete_sql_value() {
        let context = context();
        let digits = "9".repeat(65);
        let mut output = b"prefix:".to_vec();
        let mut sink = TextSink::new(&mut output);
        sink.integer_start(true, Some(216), &context).unwrap();
        sink.integer_fragment(&digits[..30], &context).unwrap();
        sink.integer_fragment(&digits[30..], &context).unwrap();
        assert_eq!(sink.output, b"prefix:");
        sink.integer_end(&context).unwrap();
        assert_eq!(output, format!("prefix:-{digits}").as_bytes());
    }

    #[test]
    fn fragmented_integer_rejections_preserve_the_sql_prefix() {
        let context = context();
        let mut output = b"prefix".to_vec();
        let mut sink = TextSink::new(&mut output);
        assert!(matches!(
            sink.integer_start(false, Some(217), &context),
            Err(ValueError::Scalar(ScalarError::Range(
                "integer exceeds the 65-digit exact SQL range"
            )))
        ));

        sink.integer_start(false, Some(216), &context).unwrap();
        sink.integer_fragment(&"9".repeat(65), &context).unwrap();
        assert!(matches!(
            sink.integer_fragment("9", &context),
            Err(ValueError::Scalar(ScalarError::Range(
                "integer exceeds the 65-digit exact SQL range"
            )))
        ));
        assert!(sink.integer_end(&context).is_err());

        for fragment in ["", "1é", "01", "+5", "-2"] {
            sink.integer_start(false, None, &context).unwrap();
            assert!(sink.integer_fragment(fragment, &context).is_err());
            assert!(sink.integer_end(&context).is_err());
        }
        sink.integer_start(false, None, &context).unwrap();
        sink.integer_fragment("0", &context).unwrap();
        assert!(sink.integer_fragment("1", &context).is_err());

        let limited = Context {
            limit: 7,
            ..context
        };
        sink.integer_start(true, None, &limited).unwrap();
        sink.integer_fragment("1", &limited).unwrap();
        assert!(matches!(
            sink.integer_end(&limited),
            Err(ValueError::Wire(WireError::Limit {
                required: 8,
                limit: 7
            }))
        ));
        assert_eq!(output, b"prefix");
    }

    #[test]
    fn another_native_sink_receives_numeric_bits_without_sql_roundtrip() {
        struct SignedParameter(Vec<u8>);
        impl Consumer for SignedParameter {
            type Context = Context;
            type Error = &'static str;
            fn write(&mut self, value: ScalarRef<'_>, _: &Context) -> Result<(), Self::Error> {
                let ScalarRef::Signed(value) = value else {
                    return Err("expected native signed integer");
                };
                self.0.extend_from_slice(&value.to_le_bytes());
                Ok(())
            }
            fn integer_start(
                &mut self,
                _: bool,
                _: Option<usize>,
                _: &Self::Context,
            ) -> Result<(), Self::Error> {
                panic!("unexpected integer stream")
            }
            fn integer_fragment(&mut self, _: &str, _: &Self::Context) -> Result<(), Self::Error> {
                panic!("unexpected integer stream")
            }
            fn integer_end(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
                panic!("unexpected integer stream")
            }
            fn decimal_start(
                &mut self,
                _: sqlaero_transcode::decimal::Header,
                _: &Context,
            ) -> Result<Option<sqlaero_transcode::decimal::Layout>, Self::Error> {
                Err("integer-only contract test")
            }
            fn decimal_fragment(&mut self, _: &str, _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
            fn decimal_end(&mut self, _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
            fn text_start(&mut self, _: Option<usize>, _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
            fn text_fragment(&mut self, _: &str, _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
            fn text_end(&mut self, _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
            fn bytes_start(&mut self, _: usize, _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
            fn bytes_fragment(&mut self, _: &[u8], _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
            fn bytes_end(&mut self, _: &Context) -> Result<(), Self::Error> {
                Err("integer-only contract test")
            }
        }
        let mut parameter = SignedParameter(Vec::new());
        parameter.write(ScalarRef::Signed(-17), &context()).unwrap();
        assert_eq!(
            parameter.0,
            [0xef, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
        );
    }

    #[test]
    fn fragments_keep_one_literal_and_both_backslash_modes() {
        for no_backslash_escapes in [false, true] {
            let context = Context {
                no_backslash_escapes,
                ..context()
            };
            let mut text = Vec::new();
            let mut sink = TextSink::new(&mut text);
            sink.text_start(Some(7), &context).unwrap();
            sink.text_fragment("中'", &context).unwrap();
            sink.text_fragment("é", &context).unwrap();
            sink.text_end(&context).unwrap();
            assert_eq!(
                text,
                if no_backslash_escapes {
                    "'中''é'".as_bytes()
                } else {
                    "'中\\'é'".as_bytes()
                }
            );
            text.clear();
            let mut sink = TextSink::new(&mut text);
            sink.bytes_start(3, &context).unwrap();
            sink.bytes_fragment(&[0, 255], &context).unwrap();
            sink.bytes_fragment(&[39], &context).unwrap();
            sink.bytes_end(&context).unwrap();
            assert_eq!(text, b"CAST(X'00FF27' AS BINARY)");
        }
    }
}
