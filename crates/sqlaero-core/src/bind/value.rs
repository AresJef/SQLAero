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
use sqlaero_transcode::temporal::{Clock, Date, Value as Temporal};
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef};

/// Native text writing failure, retaining the original typed source.
#[derive(Debug, thiserror::Error)]
pub enum ValueError {
    /// The requested binding is unavailable on this protocol or server.
    #[error("{0}")]
    UnsupportedCapability(&'static str),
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

/// Six decimal components in year, month, day, hour, minute, second order.
#[derive(Clone, Copy)]
pub struct CalendarComponents<'a> {
    /// Nonnegative base-ten ASCII digits, in their original widths.
    pub parts: &'a [&'a [u8]; 6],
    /// Explicit offset in seconds. Zero still requires confirmed UTC.
    pub offset_seconds: Option<i32>,
}

/// Direct text destination. It reuses the established scalar/codec writers and
/// never creates a Python SQL object or retains a borrowed source value.
pub struct TextSink<'a> {
    output: &'a mut Vec<u8>,
    active: Option<Active>,
}

enum Active {
    Integer(scalar::ExactInteger),
    Expression(Expression),
}

struct Expression {
    start: usize,
    remaining: usize,
    kind: ExpressionKind,
}

enum ExpressionKind {
    Geometry { srid: u32 },
    Vector { reject_subnormal: bool, comma: bool },
}

fn geometry_suffix(srid: u32) -> &'static [u8] {
    if srid == 0 {
        b")"
    } else {
        b", 'axis-order=long-lat')"
    }
}

impl<'a> TextSink<'a> {
    /// Borrow the actual current request buffer, rather than a batch value tree.
    pub fn new(output: &'a mut Vec<u8>) -> Self {
        Self {
            output,
            active: None,
        }
    }

    /// Current request size before opening the next literal.
    #[must_use]
    pub fn output_len(&self) -> usize {
        self.output.len()
    }

    fn ready(&self) -> Result<(), ValueError> {
        match self.active {
            None => Ok(()),
            Some(Active::Integer(_)) => Err(WireError::Malformed("integer is still active").into()),
            Some(Active::Expression(_)) => {
                Err(WireError::Malformed("SQL expression is still active").into())
            }
        }
    }

    fn take_integer(&mut self, message: &'static str) -> Result<scalar::ExactInteger, ValueError> {
        match self.active.take() {
            Some(Active::Integer(integer)) => Ok(integer),
            other => {
                self.active = other;
                Err(WireError::Malformed(message).into())
            }
        }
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
        }
        Ok(())
    }
}

impl TextSink<'_> {
    // All fragment errors roll back to the caller's original SQL prefix.
    fn update_expression(
        &mut self,
        finish: bool,
        write: impl FnOnce(&mut Vec<u8>, &mut Expression) -> Result<(), ValueError>,
    ) -> Result<(), ValueError> {
        let Some(Active::Expression(expression)) = &mut self.active else {
            return Err(WireError::Malformed("no active SQL expression").into());
        };
        let result = write(self.output, expression);
        if result.is_err() {
            self.output.truncate(expression.start);
        }
        if finish || result.is_err() {
            self.active = None;
        }
        result
    }

    /// Reserve the entire geometry expression before appending its prefix.
    ///
    /// # Errors
    /// Rejects an active value, width overflow, request limit or allocation failure.
    pub fn geometry_start(
        &mut self,
        srid: u32,
        wkb_len: usize,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.ready()?;
        const PREFIX: &[u8] = b"ST_GeomFromWKB(X'";
        let overhead = PREFIX.len()
            + b"', ".len()
            + IntegerBuffer::new().format(srid).len()
            + geometry_suffix(srid).len();
        let width = wkb_len
            .checked_mul(2)
            .and_then(|n| n.checked_add(overhead))
            .ok_or(WireError::Limit {
                required: usize::MAX,
                limit: context.limit,
            })?;
        writer::reserve(self.output, width, context.limit)?;
        self.active = Some(Active::Expression(Expression {
            start: self.output.len(),
            remaining: wkb_len,
            kind: ExpressionKind::Geometry { srid },
        }));
        self.output.extend_from_slice(PREFIX);
        Ok(())
    }

    /// Append a bounded block of validated WKB as uppercase hex.
    ///
    /// # Errors
    /// Rolls back the expression on a state, length or output error.
    pub fn geometry_fragment(
        &mut self,
        wkb_chunk: &[u8],
        context: &Context,
    ) -> Result<(), ValueError> {
        self.update_expression(false, |output, expression| {
            if !matches!(expression.kind, ExpressionKind::Geometry { .. }) {
                return Err(WireError::Malformed("expected a geometry expression").into());
            }
            expression.remaining = expression
                .remaining
                .checked_sub(wkb_chunk.len())
                .ok_or(WireError::Malformed("too many WKB bytes"))?;
            writer::hex_fragment(output, wkb_chunk, context.limit)?;
            Ok(())
        })
    }

    /// Close one complete geometry, preserving longitude-first axis order.
    ///
    /// # Errors
    /// Rolls back an incomplete expression or failed suffix write.
    pub fn geometry_end(&mut self, context: &Context) -> Result<(), ValueError> {
        self.update_expression(true, |output, expression| {
            let ExpressionKind::Geometry { srid } = expression.kind else {
                return Err(WireError::Malformed("expected a geometry expression").into());
            };
            if expression.remaining != 0 {
                return Err(WireError::Malformed("incomplete WKB").into());
            }
            writer::append(output, b"', ", context.limit)?;
            scalar::integer(output, srid, context.limit)?;
            writer::append(output, geometry_suffix(srid), context.limit)?;
            Ok(())
        })
    }

    /// Begin a VECTOR expression. Only prepared display may allow subnormals.
    ///
    /// # Errors
    /// Rejects an active value, invalid extent or failed prefix write.
    pub fn vector_start(
        &mut self,
        raw_len: usize,
        reject_subnormal: bool,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.ready()?;
        crate::result::vector::validate_write_length(raw_len)
            .map_err(|error| WireError::Malformed(error.0))?;
        let start = self.output.len();
        writer::append(self.output, b"STRING_TO_VECTOR('[", context.limit)?;
        self.active = Some(Active::Expression(Expression {
            start,
            remaining: raw_len,
            kind: ExpressionKind::Vector {
                reject_subnormal,
                comma: false,
            },
        }));
        Ok(())
    }

    /// Render a block of complete little-endian binary32 elements.
    ///
    /// # Errors
    /// Rolls back the expression on invalid input, unsupported values or output failure.
    pub fn vector_fragment(
        &mut self,
        f32_le_chunk: &[u8],
        context: &Context,
    ) -> Result<(), ValueError> {
        self.update_expression(false, |output, expression| {
            let ExpressionKind::Vector {
                reject_subnormal,
                comma,
            } = &mut expression.kind
            else {
                return Err(WireError::Malformed("expected a vector expression").into());
            };
            expression.remaining = expression
                .remaining
                .checked_sub(f32_le_chunk.len())
                .ok_or(WireError::Malformed("too many VECTOR bytes"))?;
            let (words, tail) = f32_le_chunk.as_chunks::<4>();
            if !tail.is_empty() {
                return Err(WireError::Malformed("unaligned VECTOR fragment").into());
            }
            let mut buffer = FloatBuffer::new();
            for word in words {
                let value = f32::from_le_bytes(*word);
                if *reject_subnormal && value.is_subnormal() {
                    return Err(ValueError::UnsupportedCapability(concat!(
                        "MySQL 9.7 text STRING_TO_VECTOR does not support subnormal float32 values; ",
                        "use prepared=True for native binary VECTOR binding"
                    )));
                }
                let text = buffer
                    .format_f32(value)
                    .ok_or(ScalarError::Range("non-finite VECTOR element"))?;
                if *comma {
                    writer::byte(output, b',', context.limit)?;
                }
                writer::append(output, text.as_bytes(), context.limit)?;
                *comma = true;
            }
            Ok(())
        })
    }

    /// Close a complete VECTOR expression.
    ///
    /// # Errors
    /// Rolls back an incomplete expression or failed suffix write.
    pub fn vector_end(&mut self, context: &Context) -> Result<(), ValueError> {
        self.update_expression(true, |output, expression| {
            if !matches!(expression.kind, ExpressionKind::Vector { .. })
                || expression.remaining != 0
            {
                return Err(WireError::Malformed("incomplete VECTOR expression").into());
            }
            writer::append(output, b"]')", context.limit)?;
            Ok(())
        })
    }

    /// Write the MySQL calendar projection into the current text request.
    ///
    /// # Errors
    /// Returns the current sink state, calendar policy or buffer failure.
    pub fn write_calendar_components(
        &mut self,
        components: CalendarComponents<'_>,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.ready()?;
        if let Some(value) = mysql_components(components, context)? {
            value.write_literal(self.output, context.limit)?;
        } else {
            temporal::write_components(self.output, *components.parts, context.limit)?;
        }
        Ok(())
    }

    /// Append a bounded native vector block with its caller-selected separator.
    /// The caller owns row delimiters and may retry scalar writes if the
    /// conservative bound does not fit. A false result leaves bytes unchanged.
    pub fn try_write_vector_chunk(
        output: &mut Vec<u8>,
        chunk: ChunkRef<'_>,
        mut comma: bool,
        limit: usize,
    ) -> bool {
        let width = match chunk {
            ChunkRef::Bool(_) => 1,
            ChunkRef::MaskedBool(_) => b"NULL".len(),
            ChunkRef::F64(_) | ChunkRef::MaskedF64(_) => scalar::FLOAT_SQL_MAX,
            _ => 20, // i64 with sign, u64, and NULL all fit.
        };
        let Some(size) = chunk.len().checked_mul(width + 1) else {
            return false;
        };
        if writer::reserve(output, size, limit).is_err() {
            return false;
        }
        let mut separator = |output: &mut Vec<u8>| {
            if comma {
                output.push(b',');
            }
            comma = true;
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
            ChunkRef::MaskedI64(slice) => chunk_integers(output, slice.iter(), separator),
            ChunkRef::MaskedU64(slice) => chunk_integers(output, slice.iter(), separator),
            ChunkRef::MaskedF64(slice) => chunk_floats(output, slice.iter(), separator),
            ChunkRef::MaskedBool(slice) => {
                for value in slice.iter() {
                    separator(output);
                    match value {
                        Some(value) => output.push(b'0' + u8::from(value)),
                        None => output.extend_from_slice(b"NULL"),
                    }
                }
            }
        }
        true
    }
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

    fn integer_start(
        &mut self,
        negative: bool,
        bit_len: Option<usize>,
        _: &Context,
    ) -> Result<(), ValueError> {
        self.ready()?;
        self.active = Some(Active::Integer(scalar::ExactInteger::new(
            negative, bit_len,
        )?));
        Ok(())
    }

    fn integer_fragment(&mut self, ascii: &str, _: &Context) -> Result<(), ValueError> {
        let mut integer = self.take_integer("integer fragment has no active integer")?;
        integer.push(ascii)?;
        self.active = Some(Active::Integer(integer));
        Ok(())
    }

    fn integer_end(&mut self, context: &Context) -> Result<(), ValueError> {
        let integer = self.take_integer("integer end has no active integer")?;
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
        writer::reserve(self.output, layout.len(), context.limit)?;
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
    date: Date,
    clock: Clock,
    offset_micros: Option<i128>,
    context: &Context,
) -> Result<(Date, Clock), ValueError> {
    match offset_micros {
        Some(_) if !context.utc_confirmed => Err(ValueError::UtcRequired),
        Some(offset) => Ok(scalar::utc(date, clock, offset)?),
        None => Ok((date, clock)),
    }
}

/// A missing offset preserves server-owned calendar validation. An explicit
/// offset, including zero, requires an accurate calendar and the UTC session.
pub(crate) fn mysql_components(
    CalendarComponents {
        parts,
        offset_seconds,
    }: CalendarComponents<'_>,
    context: &Context,
) -> Result<Option<Temporal>, ValueError> {
    match offset_seconds {
        None => Ok(None),
        Some(_) if !context.utc_confirmed => Err(ValueError::UtcRequired),
        Some(offset) => temporal::components_utc(*parts, offset)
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
            vector_supported: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: 4096,
        }
    }

    #[test]
    fn geometry_fragments_preflight_the_exact_expression() {
        for (srid, expected) in [
            (0, "SELECT ST_GeomFromWKB(X'00ABFF', 0)"),
            (
                4326,
                "SELECT ST_GeomFromWKB(X'00ABFF', 4326, 'axis-order=long-lat')",
            ),
        ] {
            for limit in [expected.len() - 1, expected.len(), expected.len() + 1] {
                let cx = Context { limit, ..context() };
                let mut sql = b"SELECT ".to_vec();
                let mut sink = TextSink::new(&mut sql);
                let result = sink.geometry_start(srid, 3, &cx);
                if limit < expected.len() {
                    assert!(
                        matches!(result,Err(ValueError::Wire(WireError::Limit {required,..})) if required == expected.len())
                    );
                    assert_eq!(sql, b"SELECT ");
                } else {
                    result.unwrap();
                    assert!(sink.write(ScalarRef::Null, &cx).is_err());
                    sink.geometry_fragment(&[0, 0xab], &cx).unwrap();
                    sink.geometry_fragment(&[255], &cx).unwrap();
                    sink.geometry_end(&cx).unwrap();
                    assert_eq!(sql, expected.as_bytes());
                }
            }
        }
    }

    #[test]
    fn failed_fragments_restore_the_prefix_and_release_the_sink() {
        let cx = context();
        let mut sql = b"SELECT ".to_vec();
        let mut sink = TextSink::new(&mut sql);
        assert!(sink.geometry_start(0, usize::MAX, &cx).is_err());
        sink.geometry_start(0, 1, &cx).unwrap();
        assert!(sink.geometry_end(&cx).is_err());
        sink.geometry_start(0, 1, &cx).unwrap();
        assert!(sink.geometry_fragment(&[1, 2], &cx).is_err());
        sink.vector_start(4, true, &cx).unwrap();
        assert!(sink.vector_fragment(&[1, 2], &cx).is_err());
        sink.vector_start(4, true, &cx).unwrap();
        assert!(sink.vector_end(&cx).is_err());
        sink.vector_start(4, true, &cx).unwrap();
        sink.vector_fragment(&[0; 4], &cx).unwrap();
        assert!(sink.vector_end(&Context { limit: 31, ..cx }).is_err());
        sink.write(ScalarRef::Null, &cx).unwrap();
        assert_eq!(sql, b"SELECT NULL");
    }

    #[test]
    fn vector_fragments_preserve_binary32_and_display_only_subnormals() {
        let cx = Context {
            vector_supported: true,
            ..context()
        };
        let mut sql = Vec::new();
        let mut sink = TextSink::new(&mut sql);
        let tiny = f32::from_bits(1).to_le_bytes();
        for reject in [true, false] {
            sink.vector_start(12, reject, &cx).unwrap();
            sink.vector_fragment(&(-0.0_f32).to_le_bytes(), &cx)
                .unwrap();
            sink.vector_fragment(&0.1_f32.to_le_bytes(), &cx).unwrap();
            let result = sink.vector_fragment(&tiny, &cx);
            if reject {
                assert!(matches!(result, Err(ValueError::UnsupportedCapability(_))));
                assert!(sink.output.is_empty());
            } else {
                result.unwrap();
                sink.vector_end(&cx).unwrap();
                assert_eq!(sink.output, b"STRING_TO_VECTOR('[-0.0,0.1,1e-45]')");
            }
        }
        sql.clear();
        let mut sink = TextSink::new(&mut sql);
        sink.vector_start(8, true, &cx).unwrap();
        sink.vector_fragment(&1.25_f32.to_le_bytes(), &cx).unwrap();
        sink.vector_fragment(&(-0.0_f32).to_le_bytes(), &cx)
            .unwrap();
        sink.vector_end(&cx).unwrap();
        assert_eq!(sql, b"STRING_TO_VECTOR('[1.25,-0.0]')");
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
