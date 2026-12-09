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

use sqlaero_transcode::value::{Consumer, ScalarRef};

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
}

impl<'a> TextSink<'a> {
    /// Borrow the actual current request buffer, rather than a batch value tree.
    pub fn new(output: &'a mut Vec<u8>) -> Self {
        Self {
            output,
            integer: None,
        }
    }

    fn ready(&self) -> Result<(), ValueError> {
        if self.integer.is_some() {
            return Err(WireError::Malformed("integer is still active").into());
        }
        Ok(())
    }
}

impl Consumer for TextSink<'_> {
    type Context = Context;
    type Error = ValueError;

    // Let direct callers fold an already known native value kind in this
    // shared implementation instead of materializing a generic dispatch.
    #[inline(always)]
    fn write(&mut self, value: ScalarRef<'_>, context: &Context) -> Result<(), ValueError> {
        self.ready()?;
        let output = &mut *self.output;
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
