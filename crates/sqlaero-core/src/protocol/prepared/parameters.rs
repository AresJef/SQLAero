//! Native COM_STMT request encoding and prepare-response validation.

use crate::bind::value::{CalendarComponents, ValueError, mysql_components};
use crate::bind::{Context, scalar, temporal, writer};
use crate::charset::codec::Codec;
use crate::protocol::framing::{MAX_MESSAGE_PAYLOAD, WireError};
use crate::protocol::lenenc;
use sqlaero_transcode::decimal::{Header, Layout, Render};
use sqlaero_transcode::temporal::{Value as Temporal, month_days};
use sqlaero_transcode::value::{Consumer, ScalarRef};

/// One current EXECUTE payload, written directly from native adapted values.
pub struct Parameters {
    output: Vec<u8>,
    limit: usize,
    expected: usize,
    position: usize,
    types: usize,
    committed: usize,
    fragment: Option<Fragment>,
    failed: bool,
}

enum Fragment {
    Text {
        prefix: usize,
        codec: Codec,
        header_width: usize,
        expected: Option<usize>,
        written: usize,
    },
    Bytes {
        remaining: usize,
    },
    Integer(scalar::ExactInteger),
    Decimal {
        remaining: usize,
    },
}

impl Parameters {
    /// Prepare one EXECUTE header and its exact number of parameter positions.
    ///
    /// # Errors
    /// Returns actual request capacity or allocation failure.
    pub fn new(statement_id: u32, expected: u16, limit: usize) -> Result<Self, ValueError> {
        let expected = usize::from(expected);
        let bitmap = expected.div_ceil(8);
        let types = 11 + bitmap;
        let length = if expected == 0 {
            10
        } else {
            types + expected * 2
        };
        let limit = limit.min(MAX_MESSAGE_PAYLOAD);
        let mut output = Vec::new();
        writer::reserve(&mut output, length, limit)?;
        output.resize(length, 0);
        output[0] = 0x17;
        output[1..5].copy_from_slice(&statement_id.to_le_bytes());
        // No server cursor, no query attributes and exactly one iteration.
        output[6] = 1;
        if expected != 0 {
            output[10 + bitmap] = 1;
        }
        Ok(Self {
            output,
            limit,
            expected,
            position: 0,
            types,
            committed: length,
            fragment: None,
            failed: false,
        })
    }

    /// Bytes already occupied and the effective logical EXECUTE limit.
    #[must_use]
    pub fn request_bounds(&self) -> (usize, usize) {
        (self.output.len(), self.limit)
    }

    /// Header charged for a buffered or streaming text parameter.
    #[must_use]
    pub fn text_header_len(length: usize, streaming: bool) -> usize {
        if streaming {
            lenenc::WIDE_LEN
        } else {
            lenenc::encoded_len(length as u64)
        }
    }

    /// Return the actual request only after every expected value was written.
    ///
    /// # Errors
    /// Rejects missing values or an unfinished fragmented parameter.
    pub fn finish(self) -> Result<Vec<u8>, ValueError> {
        if self.failed || self.fragment.is_some() || self.position != self.expected {
            return Err(WireError::Malformed("prepared parameter count mismatch").into());
        }
        Ok(self.output)
    }

    fn complete(&mut self, kind: u8, unsigned: bool) {
        self.output[self.types + self.position * 2] = kind;
        self.output[self.types + self.position * 2 + 1] = if unsigned { 128 } else { 0 };
        if kind == 6 {
            self.output[10 + self.position / 8] |= 1 << (self.position % 8);
        }
        self.position += 1;
        self.committed = self.output.len();
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), ValueError> {
        writer::append(&mut self.output, bytes, self.limit)?;
        Ok(())
    }

    fn ready(&self) -> Result<(), ValueError> {
        if self.fragment.is_some() || self.position >= self.expected {
            return Err(WireError::Malformed("invalid prepared parameter writer state").into());
        }
        Ok(())
    }

    /// Reject direct geometry parameters before writing any payload.
    ///
    /// # Errors
    /// Returns a writer state error or the unsupported binding policy.
    pub fn write_geometry(
        &mut self,
        _srid: u32,
        _wkb: &[u8],
        _context: &Context,
    ) -> Result<(), ValueError> {
        self.write_encoded(|_| {
            Err(ValueError::UnsupportedCapability(concat!(
                "GEOMETRY parameters are not supported in MySQL prepared statements; ",
                "pass WKB bytes and SRID to ST_GeomFromWKB(%s, %s, 'axis-order=long-lat') ",
                "or use a text cursor"
            )))
        })
    }

    /// Bind one native VECTOR without reformatting its little-endian words.
    ///
    /// # Errors
    /// Rejects unsupported servers, invalid vectors and failed packet writes.
    pub fn write_vector(&mut self, raw: &[u8], context: &Context) -> Result<(), ValueError> {
        self.write_encoded(|parameters| {
            if !context.vector_supported {
                return Err(ValueError::UnsupportedCapability(
                    "VECTOR prepared parameters require MySQL 9.7 or newer",
                ));
            }
            crate::result::vector::validate_write_bytes(raw)
                .map_err(|error| WireError::Malformed(error.0))?;
            parameters.bytes(raw)?;
            Ok((242, false))
        })
    }

    fn begin_text(
        &mut self,
        utf8_length: Option<usize>,
        context: &Context,
    ) -> Result<(), ValueError> {
        let prefix = self.output.len();
        let codec = context.codec;
        let encoded_length = if codec.is_utf8() { utf8_length } else { None };
        // A fixed wide marker avoids moving a completed multi-fragment value.
        let header_width = if encoded_length.is_some_and(|len| lenenc::encoded_len(len as u64) == 1)
        {
            1
        } else {
            lenenc::WIDE_LEN
        };
        self.reserve_parameter(header_width, encoded_length.unwrap_or(0))?;
        self.output.resize(prefix + header_width, 0);
        self.fragment = Some(Fragment::Text {
            prefix,
            codec,
            header_width,
            expected: utf8_length,
            written: 0,
        });
        Ok(())
    }

    fn append_text(&mut self, value: &str, context: &Context) -> Result<(), ValueError> {
        let Some(Fragment::Text {
            codec,
            expected,
            written,
            ..
        }) = &mut self.fragment
        else {
            return Err(WireError::Malformed("text fragment without a text parameter").into());
        };
        if codec.name() != context.codec.name() {
            return Err(WireError::Malformed("prepared text parameter codec changed").into());
        }
        let next = written
            .checked_add(value.len())
            .filter(|next| expected.is_none_or(|expected| *next <= expected))
            .ok_or(WireError::Malformed("text parameter source length changed"))?;
        codec.encode(value, &mut self.output, self.limit)?;
        *written = next;
        Ok(())
    }

    fn finish_text(&mut self) -> Result<(), ValueError> {
        let Some(Fragment::Text {
            prefix,
            header_width,
            expected,
            written,
            ..
        }) = self.fragment
        else {
            return Err(WireError::Malformed("text end without a text parameter").into());
        };
        if expected.is_some_and(|expected| written != expected) {
            return Err(WireError::Malformed("incomplete prepared text parameter").into());
        }
        let length = self.output.len() - prefix - header_width;
        lenenc::write_into(
            length as u64,
            &mut self.output[prefix..prefix + header_width],
        )?;
        self.fragment = None;
        Ok(())
    }

    fn begin_bytes(&mut self, length: usize) -> Result<(), ValueError> {
        self.bytes_prefix(length)?;
        self.fragment = Some(Fragment::Bytes { remaining: length });
        Ok(())
    }

    fn append_bytes(&mut self, value: &[u8]) -> Result<(), ValueError> {
        let Some(Fragment::Bytes { remaining }) = self.fragment else {
            return Err(WireError::Malformed("bytes fragment without a binary parameter").into());
        };
        let remaining = remaining
            .checked_sub(value.len())
            .ok_or(WireError::Malformed(
                "binary parameter source length changed",
            ))?;
        self.output.extend_from_slice(value);
        self.fragment = Some(Fragment::Bytes { remaining });
        Ok(())
    }

    fn finish_bytes(&mut self) -> Result<(), ValueError> {
        if !matches!(self.fragment, Some(Fragment::Bytes { remaining: 0 })) {
            return Err(WireError::Malformed("incomplete prepared binary parameter").into());
        }
        self.fragment = None;
        Ok(())
    }

    fn bytes_prefix(&mut self, length: usize) -> Result<(), ValueError> {
        let width = lenenc::encoded_len(length as u64);
        self.reserve_parameter(width, length)?;
        let prefix = self.output.len();
        self.output.resize(prefix + width, 0);
        lenenc::write_into(length as u64, &mut self.output[prefix..])?;
        Ok(())
    }

    fn reserve_parameter(&mut self, header: usize, length: usize) -> Result<(), ValueError> {
        let total = header.checked_add(length).ok_or(WireError::Limit {
            required: usize::MAX,
            limit: self.limit,
        })?;
        writer::reserve(&mut self.output, total, self.limit)?;
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<(), ValueError> {
        self.bytes_prefix(bytes.len())?;
        self.output.extend_from_slice(bytes);
        Ok(())
    }

    fn text(&mut self, value: &str, context: &Context) -> Result<(), ValueError> {
        if context.codec.is_utf8() {
            return self.bytes(value.as_bytes());
        }
        self.begin_text(Some(value.len()), context)?;
        self.append_text(value, context)?;
        self.finish_text()
    }

    fn temporal(&mut self, value: Temporal) -> Result<u8, ValueError> {
        let value = temporal::mysql_precision(value)?;
        match value {
            Temporal::Date { year, month, day } if normal_date(year, month, day) => {
                self.append(&[4, year as u8, (year >> 8) as u8, month, day])?;
                return Ok(10);
            }
            Temporal::Datetime {
                year,
                month,
                day,
                second,
                nanosecond,
            } if normal_date(year, month, day) && second < 86_400 => {
                let micros = nanosecond / 1000;
                let mut wire = [
                    if micros == 0 { 7 } else { 11 },
                    year as u8,
                    (year >> 8) as u8,
                    month,
                    day,
                    (second / 3600) as u8,
                    (second / 60 % 60) as u8,
                    (second % 60) as u8,
                    0,
                    0,
                    0,
                    0,
                ];
                wire[8..].copy_from_slice(&micros.to_le_bytes());
                let width = usize::from(wire[0]) + 1;
                self.append(&wire[..width])?;
                return Ok(12);
            }
            Temporal::Clock {
                negative,
                second,
                nanosecond,
            }
            | Temporal::Duration {
                negative,
                second,
                nanosecond,
            } if second <= 3_020_399 => {
                self.native_duration(negative, second, nanosecond / 1000)?;
                return Ok(11);
            }
            _ => (),
        }
        let text = temporal::stamp(value, false)?;
        self.bytes(text.as_bytes())?;
        Ok(253)
    }

    fn native_duration(
        &mut self,
        negative: bool,
        seconds: u128,
        micros: u32,
    ) -> Result<(), ValueError> {
        if seconds == 0 && micros == 0 {
            return self.append(&[0]);
        }
        let days = (seconds / 86_400) as u32;
        let mut wire = [0; 13];
        wire[0] = if micros == 0 { 8 } else { 12 };
        wire[1] = u8::from(negative);
        wire[2..6].copy_from_slice(&days.to_le_bytes());
        wire[6] = (seconds / 3600 % 24) as u8;
        wire[7] = (seconds / 60 % 60) as u8;
        wire[8] = (seconds % 60) as u8;
        wire[9..].copy_from_slice(&micros.to_le_bytes());
        let width = usize::from(wire[0]) + 1;
        self.append(&wire[..width])
    }

    fn encode(
        &mut self,
        value: ScalarRef<'_>,
        context: &Context,
    ) -> Result<(u8, bool), ValueError> {
        let kind = match value {
            ScalarRef::Null => 6,
            ScalarRef::Boolean(value) => {
                self.append(&[u8::from(value)])?;
                1
            }
            ScalarRef::Signed(value) => {
                self.append(&value.to_le_bytes())?;
                8
            }
            ScalarRef::Unsigned(value) => {
                self.append(&value.to_le_bytes())?;
                return Ok((8, true));
            }
            ScalarRef::Float(value) if !value.is_finite() => 6,
            ScalarRef::Float(value) => {
                self.append(&value.to_le_bytes())?;
                5
            }
            ScalarRef::Decimal {
                negative,
                digits,
                exponent,
            } => {
                let header = digits
                    .inspect(negative, exponent)
                    .map_err(scalar::ScalarError::Range)?;
                let layout = scalar::decimal_layout(header)?;
                let mut render = Render::new(digits, layout).map_err(scalar::ScalarError::Range)?;
                self.bytes_prefix(layout.len())?;
                render.write_all::<128, ValueError>(|chunk| {
                    self.output.extend_from_slice(chunk);
                    Ok(())
                })?;
                246
            }
            ScalarRef::Bytes(value) => {
                self.bytes(value)?;
                252
            }
            ScalarRef::Text(value) => {
                self.text(value, context)?;
                253
            }
            ScalarRef::Uuid(value) => {
                let text = sqlaero_transcode::identifier::UuidText::new(value);
                self.text(text.as_str(), context)?;
                253
            }
            ScalarRef::Date(value) => self.temporal(Temporal::Date {
                year: i128::from(value.year),
                month: value.month,
                day: value.day,
            })?,
            ScalarRef::Datetime {
                date,
                clock,
                offset_micros,
            } => {
                let (date, clock) =
                    crate::bind::value::mysql_datetime(date, clock, offset_micros, context)?;
                self.temporal(Temporal::Datetime {
                    year: i128::from(date.year),
                    month: date.month,
                    day: date.day,
                    second: u32::from(clock.hour) * 3600
                        + u32::from(clock.minute) * 60
                        + u32::from(clock.second),
                    nanosecond: clock_nanoseconds(clock.microsecond)?,
                })?
            }
            ScalarRef::Time { clock, .. } => self.temporal(Temporal::Clock {
                negative: false,
                second: u128::from(clock.hour) * 3600
                    + u128::from(clock.minute) * 60
                    + u128::from(clock.second),
                nanosecond: clock_nanoseconds(clock.microsecond)?,
            })?,
            ScalarRef::Duration(micros) => {
                let absolute = micros.unsigned_abs();
                self.temporal(Temporal::Duration {
                    negative: micros < 0,
                    second: absolute / 1_000_000,
                    nanosecond: (absolute % 1_000_000) as u32 * 1000,
                })?
            }
            ScalarRef::Ticks {
                value,
                unit,
                multiplier,
                kind,
            } => self.temporal(temporal::decompose(value, unit, multiplier, kind)?)?,
            ScalarRef::UtcTicks {
                value,
                unit,
                multiplier,
                ..
            } => {
                if !context.utc_confirmed {
                    return Err(ValueError::UtcRequired);
                }
                self.temporal(temporal::decompose(
                    value,
                    unit,
                    multiplier,
                    sqlaero_transcode::temporal::TimeKind::DateTime,
                )?)?
            }
            ScalarRef::ClockTicks {
                value,
                unit,
                multiplier,
            } => self.temporal(temporal::decompose_clock(value, unit, multiplier)?)?,
            ScalarRef::DateDays(value) => self.temporal(temporal::decompose_date(value)?)?,
        };
        Ok((kind, false))
    }
    /// Encode one MySQL calendar parameter, preserving the character fallback.
    ///
    /// # Errors
    /// Returns the current parameter state, calendar policy or buffer failure.
    pub fn write_calendar_components(
        &mut self,
        components: CalendarComponents<'_>,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.write_encoded(|parameters| parameters.encode_calendar_components(components, context))
    }

    fn encode_calendar_components(
        &mut self,
        components: CalendarComponents<'_>,
        context: &Context,
    ) -> Result<(u8, bool), ValueError> {
        let parts = components.parts;
        let kind = if let Some(value) = mysql_components(components, context)? {
            self.temporal(value)?
        } else {
            let mut values = [0_u32; 6];
            for (part, target) in parts.iter().zip(&mut values) {
                // Continue checking digits past overflow. Those components
                // use their original spelling in the text representation.
                let parsed = part.iter().try_fold(0_u32, |value, digit| {
                    let digit = digit.wrapping_sub(b'0');
                    (digit < 10).then(|| value.saturating_mul(10).saturating_add(u32::from(digit)))
                });
                *target = parsed
                    .filter(|_| !part.is_empty())
                    .ok_or(scalar::ScalarError::Range(
                        "calendar components must contain nonnegative integer digits",
                    ))?;
            }
            if values[1] <= 12
                && values[2] <= 31
                && normal_date(i128::from(values[0]), values[1] as u8, values[2] as u8)
                && values[3] < 24
                && values[4] < 60
                && values[5] < 60
            {
                self.temporal(Temporal::Datetime {
                    year: i128::from(values[0]),
                    month: values[1] as u8,
                    day: values[2] as u8,
                    second: values[3] * 3600 + values[4] * 60 + values[5],
                    nanosecond: 0,
                })?
            } else {
                let length = temporal::components_width(*parts, false).ok_or(WireError::Limit {
                    required: usize::MAX,
                    limit: self.limit,
                })?;
                self.bytes_prefix(length)?;
                temporal::append_components(&mut self.output, *parts, false);
                253
            }
        };
        Ok((kind, false))
    }

    #[inline]
    fn perform<T>(
        &mut self,
        action: impl FnOnce(&mut Self) -> Result<T, ValueError>,
    ) -> Result<T, ValueError> {
        if self.failed {
            return Err(WireError::Malformed("failed prepared parameter writer").into());
        }
        let result = action(self);
        if result.is_err() {
            self.output.truncate(self.committed);
            self.fragment = None;
            self.failed = true;
        }
        result
    }

    #[inline]
    fn write_encoded(
        &mut self,
        encode: impl FnOnce(&mut Self) -> Result<(u8, bool), ValueError>,
    ) -> Result<(), ValueError> {
        self.perform(|parameters| {
            parameters.ready()?;
            let (kind, unsigned) = encode(parameters)?;
            parameters.complete(kind, unsigned);
            Ok(())
        })
    }
}

impl Consumer for Parameters {
    type Context = Context;
    type Error = ValueError;

    fn write(&mut self, value: ScalarRef<'_>, context: &Context) -> Result<(), ValueError> {
        self.write_encoded(|parameters| parameters.encode(value, context))
    }

    fn integer_start(
        &mut self,
        negative: bool,
        bit_len: Option<usize>,
        _: &Context,
    ) -> Result<(), ValueError> {
        self.perform(|parameters| {
            parameters.ready()?;
            parameters.fragment = Some(Fragment::Integer(scalar::ExactInteger::new(
                negative, bit_len,
            )?));
            Ok(())
        })
    }

    fn integer_fragment(&mut self, ascii: &str, _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| {
            let Some(Fragment::Integer(integer)) = &mut parameters.fragment else {
                return Err(
                    WireError::Malformed("integer fragment without an active parameter").into(),
                );
            };
            integer.push(ascii)?;
            Ok(())
        })
    }

    fn integer_end(&mut self, _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| {
            let Some(Fragment::Integer(integer)) = parameters.fragment.take() else {
                return Err(WireError::Malformed("integer end without an active parameter").into());
            };
            let text = integer.finish()?;
            parameters.bytes(text.as_bytes())?;
            parameters.complete(246, false);
            Ok(())
        })
    }

    fn decimal_start(&mut self, header: Header, _: &Context) -> Result<Option<Layout>, ValueError> {
        self.perform(|parameters| {
            parameters.ready()?;
            if header.category().is_some() {
                parameters.complete(6, false);
                return Ok(None);
            }
            let layout = scalar::decimal_layout(header)?;
            parameters.bytes_prefix(layout.len())?;
            parameters.fragment = Some(Fragment::Decimal {
                remaining: layout.len(),
            });
            Ok(Some(layout))
        })
    }

    fn decimal_fragment(&mut self, ascii: &str, _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| {
            let Some(Fragment::Decimal { remaining }) = &mut parameters.fragment else {
                return Err(
                    WireError::Malformed("decimal fragment without a decimal parameter").into(),
                );
            };
            *remaining = remaining
                .checked_sub(ascii.len())
                .ok_or(WireError::Malformed("decimal source length changed"))?;
            parameters.output.extend_from_slice(ascii.as_bytes());
            Ok(())
        })
    }

    fn decimal_end(&mut self, _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| {
            if !matches!(
                parameters.fragment,
                Some(Fragment::Decimal { remaining: 0 })
            ) {
                return Err(WireError::Malformed("incomplete prepared decimal parameter").into());
            }
            parameters.fragment = None;
            parameters.complete(246, false);
            Ok(())
        })
    }

    fn text_start(
        &mut self,
        utf8_length: Option<usize>,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.perform(|parameters| {
            parameters.ready()?;
            parameters.begin_text(utf8_length, context)
        })
    }

    fn text_fragment(&mut self, value: &str, context: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| parameters.append_text(value, context))
    }

    fn text_end(&mut self, _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| {
            parameters.finish_text()?;
            parameters.complete(253, false);
            Ok(())
        })
    }

    fn bytes_start(&mut self, length: usize, _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| {
            parameters.ready()?;
            parameters.begin_bytes(length)
        })
    }

    fn bytes_fragment(&mut self, value: &[u8], _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| parameters.append_bytes(value))
    }

    fn bytes_end(&mut self, _: &Context) -> Result<(), ValueError> {
        self.perform(|parameters| {
            parameters.finish_bytes()?;
            parameters.complete(252, false);
            Ok(())
        })
    }
}

fn clock_nanoseconds(microsecond: u32) -> Result<u32, scalar::ScalarError> {
    microsecond
        .checked_mul(1000)
        .ok_or(scalar::ScalarError::Range(
            "clock microseconds exceed the native nanosecond range",
        ))
}

fn normal_date(year: i128, month: u8, day: u8) -> bool {
    (1000..=9999).contains(&year)
        && (1..=12).contains(&month)
        && day != 0
        && day <= month_days(year, month)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlaero_transcode::temporal::{Clock, Date, TimeKind, TimeUnit};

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
    fn spatial_capabilities_and_vector_wire_boundaries() {
        let mut cx = context();
        let mut old = Parameters::new(1, 1, 100).unwrap();
        assert!(matches!(
            old.write_vector(&[0; 4], &cx),
            Err(ValueError::UnsupportedCapability(_))
        ));
        cx.vector_supported = true;
        let mut geometry = Parameters::new(1, 1, 100).unwrap();
        assert!(matches!(
            geometry.write_geometry(4326, &[], &cx),
            Err(ValueError::UnsupportedCapability(_))
        ));
        for invalid in [&[][..], &[0; 3], &f32::INFINITY.to_le_bytes()] {
            let mut writer = Parameters::new(1, 1, 100).unwrap();
            assert!(writer.write_vector(invalid, &cx).is_err());
            assert!(writer.finish().is_err());
        }
        for (dimension, prefix) in [
            (62, &[248][..]),
            (63, &[252, 252, 0]),
            (16383, &[252, 252, 255]),
        ] {
            let raw = f32::from_bits(1).to_le_bytes().repeat(dimension);
            let mut writer = Parameters::new(1, 1, 65549).unwrap();
            writer.write_vector(&raw, &cx).unwrap();
            let packet = writer.finish().unwrap();
            let expected = [
                &[0x17, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0xf2, 0][..],
                prefix,
                &raw,
            ]
            .concat();
            assert_eq!(packet, expected);
            if dimension == 16383 {
                assert_eq!(packet.len(), 65549);
                let mut short = Parameters::new(1, 1, 65548).unwrap();
                let original = short.output.clone();
                assert!(matches!(
                    short.write_vector(&raw, &cx),
                    Err(ValueError::Wire(WireError::Limit {
                        required: 65549,
                        limit: 65548
                    }))
                ));
                assert_eq!(short.output, original);
                assert_eq!(short.position, 0);
                assert!(short.finish().is_err());
            }
        }
    }

    #[test]
    fn execute_header_null_bitmap_and_type_table_describe_each_current_value() {
        let mut writer = Parameters::new(0x1234_5678, 4, 4096).unwrap();
        for value in [
            ScalarRef::Signed(i64::MIN),
            ScalarRef::Unsigned(u64::MAX),
            ScalarRef::Null,
            ScalarRef::Float(-0.0),
        ] {
            writer.write(value, &context()).unwrap();
        }
        let bytes = writer.finish().unwrap();
        assert_eq!(
            &bytes[..12],
            &[0x17, 0x78, 0x56, 0x34, 0x12, 0, 1, 0, 0, 0, 4, 1]
        );
        assert_eq!(&bytes[12..20], &[8, 0, 8, 128, 6, 0, 5, 0]);
        assert_eq!(&bytes[20..28], &i64::MIN.to_le_bytes());
        assert_eq!(&bytes[28..36], &u64::MAX.to_le_bytes());
        assert_eq!(&bytes[36..44], &(-0.0_f64).to_le_bytes());
    }

    #[test]
    fn exact_decimal_payload_keeps_numeric_type_and_full_digits() {
        let mut writer = Parameters::new(9, 2, 4096).unwrap();
        writer.integer_start(false, None, &context()).unwrap();
        writer
            .integer_fragment("1234567890123456789012345678901234567890", &context())
            .unwrap();
        writer.integer_end(&context()).unwrap();
        writer
            .write(
                ScalarRef::Decimal {
                    negative: true,
                    digits: sqlaero_transcode::decimal::Digits::Values(&[1, 2, 3, 4, 5, 0, 0]),
                    exponent: -5,
                },
                &context(),
            )
            .unwrap();
        let bytes = writer.finish().unwrap();
        assert_eq!(&bytes[12..16], &[246, 0, 246, 0]);
        assert_eq!(
            &bytes[16..],
            b"\x281234567890123456789012345678901234567890\x09-12.34500"
        );
    }

    #[test]
    fn fragmented_integer_encodes_a_length_prefixed_exact_decimal() {
        let context = context();
        let mut parameters = Parameters::new(9, 1, 4096).unwrap();
        let digits = "9".repeat(65);
        parameters.integer_start(true, Some(216), &context).unwrap();
        parameters
            .integer_fragment(&digits[..30], &context)
            .unwrap();
        parameters
            .integer_fragment(&digits[30..], &context)
            .unwrap();
        assert_eq!(parameters.output.len(), 14);
        parameters.integer_end(&context).unwrap();
        let payload = parameters.finish().unwrap();
        assert_eq!(&payload[12..16], &[246, 0, 66, b'-']);
        assert_eq!(&payload[16..], digits.as_bytes());
    }

    #[test]
    fn fragmented_integer_rejections_do_not_publish_a_parameter() {
        let context = context();
        let mut parameters = Parameters::new(9, 1, 4096).unwrap();
        let before = parameters.output.clone();
        assert!(matches!(
            parameters.integer_start(false, Some(217), &context),
            Err(ValueError::Scalar(scalar::ScalarError::Range(
                "integer exceeds the 65-digit exact SQL range"
            )))
        ));
        assert_eq!(parameters.output, before);
        assert!(parameters.finish().is_err());

        for invalid in ["9", "x", "00", "", "２"] {
            let mut parameters = Parameters::new(9, 1, 4096).unwrap();
            parameters.integer_start(false, None, &context).unwrap();
            if invalid == "9" {
                parameters
                    .integer_fragment(&"9".repeat(65), &context)
                    .unwrap();
            }
            let error = parameters.integer_fragment(invalid, &context).unwrap_err();
            if invalid == "9" {
                assert!(matches!(
                    error,
                    ValueError::Scalar(scalar::ScalarError::Range(_))
                ));
            }
            assert_eq!(parameters.output, before);
            assert!(parameters.integer_end(&context).is_err());
            assert!(parameters.finish().is_err());
        }

        let mut limited = Parameters::new(9, 1, 15).unwrap();
        limited.integer_start(true, None, &context).unwrap();
        limited.integer_fragment("1", &context).unwrap();
        assert!(matches!(
            limited.integer_end(&context),
            Err(ValueError::Wire(WireError::Limit {
                required: 17,
                limit: 15
            }))
        ));
        assert_eq!(limited.output, before);
        assert!(limited.finish().is_err());
    }

    #[test]
    fn fragmented_decimal_keeps_numeric_kind_and_rejects_incomplete_or_crossed_values() {
        use sqlaero_transcode::decimal::Inspect;
        let mut inspect = Inspect::default();
        for digit in [1, 2, 0, 0] {
            inspect.digit(digit).unwrap();
        }
        let header = inspect.finish(false, -2).unwrap();
        let ctx = context();
        let mut value = Parameters::new(7, 1, 4096).unwrap();
        assert_eq!(value.decimal_start(header, &ctx).unwrap().unwrap().len(), 5);
        value.decimal_fragment("12.", &ctx).unwrap();
        value.decimal_fragment("00", &ctx).unwrap();
        value.decimal_end(&ctx).unwrap();
        let bytes = value.finish().unwrap();
        assert_eq!(&bytes[12..14], &[246, 0]);
        assert_eq!(&bytes[14..], b"\x0512.00");

        for action in 0..4 {
            let mut value = Parameters::new(7, 1, 4096).unwrap();
            value.decimal_start(header, &ctx).unwrap();
            assert!(
                match action {
                    0 => value.decimal_end(&ctx),
                    1 => value.decimal_fragment("123456", &ctx),
                    2 => value.bytes_fragment(b"12.00", &ctx),
                    _ => value.text_fragment("12.00", &ctx),
                }
                .is_err()
            );
            assert!(value.finish().is_err());
        }
        let mut limited = Parameters::new(7, 1, 16).unwrap();
        assert!(limited.decimal_start(header, &ctx).is_err());
        assert!(limited.finish().is_err());
    }

    #[test]
    fn decimal_start_checks_writer_state_before_source_range() {
        use sqlaero_transcode::decimal::{Digits, Special};

        let context = context();
        let overwide = Digits::Ascii(b"1", b"").inspect(false, 65).unwrap();
        let special = Header::special(false, Special::Infinity);

        let mut fresh = Parameters::new(7, 1, 100).unwrap();
        let original = fresh.output.clone();
        assert!(matches!(
            fresh.decimal_start(overwide, &context),
            Err(ValueError::Scalar(scalar::ScalarError::Range(_)))
        ));
        assert!(matches!(
            fresh.decimal_start(overwide, &context),
            Err(ValueError::Wire(WireError::Malformed(
                "failed prepared parameter writer"
            )))
        ));
        assert_eq!(fresh.output, original);

        for header in [overwide, special] {
            let mut active = Parameters::new(7, 1, 100).unwrap();
            active.bytes_start(2, &context).unwrap();
            active.bytes_fragment(b"x", &context).unwrap();
            assert!(matches!(
                active.decimal_start(header, &context),
                Err(ValueError::Wire(WireError::Malformed(
                    "invalid prepared parameter writer state"
                )))
            ));
            assert_eq!(active.output, original);
            assert!(active.bytes_end(&context).is_err());
            assert!(active.finish().is_err());
        }

        let mut full = Parameters::new(7, 1, 100).unwrap();
        assert_eq!(
            full.decimal_start(special, &context)
                .unwrap()
                .map(Layout::len),
            None
        );
        let completed = full.output.clone();
        assert_eq!(&completed[10..], &[1, 1, 6, 0]);
        assert!(matches!(
            full.decimal_start(overwide, &context),
            Err(ValueError::Wire(WireError::Malformed(
                "invalid prepared parameter writer state"
            )))
        ));
        assert_eq!(full.output, completed);
    }

    #[test]
    fn known_utf8_text_uses_minimal_lengths_and_rolls_back_at_packet_limits() {
        let context = context();
        for (length, header) in [
            (250, &[250][..]),
            (251, &[252, 251, 0]),
            (65535, &[252, 255, 255]),
            (65536, &[253, 0, 0, 1]),
        ] {
            let text = "a".repeat(length);
            let full = 14 + header.len() + length;
            let mut short = Parameters::new(1, 1, full - 1).unwrap();
            let original = short.output.clone();
            assert!(matches!(
                short.write(ScalarRef::Text(&text), &context),
                Err(ValueError::Wire(WireError::Limit { required, limit }))
                    if required == full && limit == full - 1
            ));
            assert_eq!(short.output, original);
            assert!(matches!(
                short.write(ScalarRef::Text("ok"), &context),
                Err(ValueError::Wire(WireError::Malformed(
                    "failed prepared parameter writer"
                )))
            ));
            assert!(short.finish().is_err());

            let mut exact = Parameters::new(1, 1, full).unwrap();
            exact.write(ScalarRef::Text(&text), &context).unwrap();
            let packet = exact.finish().unwrap();
            assert_eq!(packet.len(), full);
            assert_eq!(&packet[12..14], &[253, 0]);
            assert_eq!(&packet[14..14 + header.len()], header);
            assert_eq!(&packet[14 + header.len()..], text.as_bytes());
        }
    }

    #[test]
    fn full_parameter_limits_include_existing_payload_and_length_marker() {
        use sqlaero_transcode::decimal::Digits;

        let context = context();
        let date = Date {
            year: 2026,
            month: 1,
            day: 1,
        };
        let clock = Clock {
            hour: 0,
            minute: 0,
            second: 0,
            microsecond: 1,
        };
        let wide_text = "a".repeat(251);
        for (value, width) in [
            (
                ScalarRef::Datetime {
                    date,
                    clock,
                    offset_micros: None,
                },
                12,
            ),
            (ScalarRef::Duration(1), 13),
            (
                ScalarRef::Date(Date {
                    year: 10_000,
                    ..date
                }),
                12,
            ),
            (ScalarRef::Text("é"), 3),
            (ScalarRef::Text(&wide_text), 254),
            (
                ScalarRef::Decimal {
                    negative: false,
                    digits: Digits::Ascii(b"0", b""),
                    exponent: -300,
                },
                305,
            ),
        ] {
            // Two slots take 16 bytes. The completed first value takes 8.
            let full = 24 + width;
            for limit in [24, full - 1, full] {
                let mut writer = Parameters::new(1, 2, limit).unwrap();
                writer.write(ScalarRef::Signed(7), &context).unwrap();
                let completed = writer.output.clone();
                if limit < full {
                    assert!(matches!(
                        writer.write(value, &context),
                        Err(ValueError::Wire(WireError::Limit { required, limit: actual }))
                            if required == full && actual == limit
                    ));
                    assert_eq!(writer.output, completed);
                    assert!(writer.finish().is_err());
                } else {
                    writer.write(value, &context).unwrap();
                    assert_eq!(writer.finish().unwrap().len(), full);
                }
            }
        }

        let parts = [b"2026".as_slice(), b"13", b"32", b"24", b"60", b"61"];
        let components = CalendarComponents {
            parts: &parts,
            offset_seconds: None,
        };
        let mut writer = Parameters::new(1, 1, 14).unwrap();
        let original = writer.output.clone();
        assert!(matches!(
            writer.write_calendar_components(components, &context),
            Err(ValueError::Wire(WireError::Limit {
                required: 34,
                limit: 14
            }))
        ));
        assert_eq!(writer.output, original);

        let mut writer = Parameters::new(1, 1, 17).unwrap();
        let original = writer.output.clone();
        assert!(matches!(
            writer.text_start(Some(3), &context),
            Err(ValueError::Wire(WireError::Limit {
                required: 18,
                limit: 17
            }))
        ));
        assert_eq!(writer.output, original);
    }

    #[test]
    fn invalid_clock_microseconds_are_checked_before_the_parameter_is_written() {
        let context = context();
        let date = Date {
            year: 2026,
            month: 1,
            day: 1,
        };
        for microsecond in [u32::MAX / 1000, u32::MAX / 1000 + 1, u32::MAX] {
            let clock = Clock {
                hour: 0,
                minute: 0,
                second: 0,
                microsecond,
            };
            for value in [
                ScalarRef::Time {
                    clock,
                    offset_micros: None,
                },
                ScalarRef::Datetime {
                    date,
                    clock,
                    offset_micros: None,
                },
            ] {
                let mut writer = Parameters::new(1, 1, 100).unwrap();
                let original = writer.output.clone();
                assert!(matches!(
                    writer.write(value, &context),
                    Err(ValueError::Scalar(scalar::ScalarError::Range(_)))
                ));
                assert_eq!(writer.output, original);
                assert!(writer.finish().is_err());
            }
        }
    }

    #[test]
    fn native_temporal_payloads_keep_microseconds_without_text_roundtrip() {
        let mut writer = Parameters::new(9, 2, 4096).unwrap();
        writer
            .write(
                ScalarRef::Datetime {
                    date: Date {
                        year: 2026,
                        month: 11,
                        day: 5,
                    },
                    clock: Clock {
                        hour: 1,
                        minute: 2,
                        second: 3,
                        microsecond: 4,
                    },
                    offset_micros: None,
                },
                &context(),
            )
            .unwrap();
        writer
            .write(ScalarRef::Duration(-183_845_123_456), &context())
            .unwrap();
        let bytes = writer.finish().unwrap();
        assert_eq!(&bytes[12..16], &[12, 0, 11, 0]);
        assert_eq!(&bytes[16..28], &[11, 0xea, 7, 11, 5, 1, 2, 3, 4, 0, 0, 0]);
        assert_eq!(
            &bytes[28..],
            &[12, 1, 2, 0, 0, 0, 3, 4, 5, 0x40, 0xe2, 1, 0]
        );
    }

    #[test]
    fn zero_parameter_execute_omits_bind_header_and_counts_are_strict() {
        assert_eq!(
            Parameters::new(1, 0, 10).unwrap().finish().unwrap(),
            &[0x17, 1, 0, 0, 0, 0, 1, 0, 0, 0]
        );
        assert!(Parameters::new(1, 1, 4096).unwrap().finish().is_err());
        assert!(
            Parameters::new(1, 0, 4096)
                .unwrap()
                .write(ScalarRef::Null, &context())
                .is_err()
        );
        assert!(Parameters::new(1, u16::MAX, 4096).is_err());
    }

    #[test]
    fn chunked_text_counts_actual_encoded_bytes_and_one_parameter_position() {
        let mut context = context();
        context.codec = Codec::new(
            crate::charset::resolve(Some("latin1"), None)
                .unwrap()
                .charset,
        );
        let mut writer = Parameters::new(1, 2, 4096).unwrap();
        writer.text_start(Some(3), &context).unwrap();
        writer.text_fragment("é", &context).unwrap();
        writer.text_fragment("'", &context).unwrap();
        writer.text_end(&context).unwrap();
        writer.write(ScalarRef::Signed(7), &context).unwrap();
        let bytes = writer.finish().unwrap();
        assert_eq!(&bytes[12..16], &[253, 0, 8, 0]);
        assert_eq!(&bytes[16..27], &[254, 2, 0, 0, 0, 0, 0, 0, 0, 0xe9, b'\'']);
        assert_eq!(&bytes[27..], &7_i64.to_le_bytes());
    }

    #[test]
    fn fragmented_text_rejects_codec_switches_with_either_length_marker() {
        let utf8 = context();
        let mut latin1 = context();
        latin1.codec = Codec::new(
            crate::charset::resolve(Some("latin1"), None)
                .unwrap()
                .charset,
        );
        for (first, second) in [(&utf8, &latin1), (&latin1, &utf8)] {
            let mut writer = Parameters::new(1, 2, 100).unwrap();
            writer.write(ScalarRef::Signed(7), first).unwrap();
            let completed = writer.output.clone();
            writer.text_start(Some(3), first).unwrap();
            writer.text_fragment("a", first).unwrap();
            assert!(matches!(
                writer.text_fragment("é", second),
                Err(ValueError::Wire(WireError::Malformed(
                    "prepared text parameter codec changed"
                )))
            ));
            assert_eq!(writer.output, completed);
            assert!(writer.text_end(first).is_err());
            assert!(writer.finish().is_err());
        }
    }

    #[test]
    fn unmeasured_source_utf8_keeps_actual_encoding_length_and_one_position() {
        let mut context = context();
        context.codec = Codec::new(
            crate::charset::resolve(Some("latin1"), None)
                .unwrap()
                .charset,
        );
        let mut writer = Parameters::new(1, 1, 4096).unwrap();
        writer.text_start(None, &context).unwrap();
        writer.text_fragment("é", &context).unwrap();
        writer.text_fragment("'", &context).unwrap();
        writer.text_end(&context).unwrap();
        let bytes = writer.finish().unwrap();
        assert_eq!(&bytes[12..14], &[253, 0]);
        assert_eq!(&bytes[14..], &[254, 2, 0, 0, 0, 0, 0, 0, 0, 0xe9, b'\'']);
    }

    #[test]
    fn fragmented_payload_cannot_finish_after_wrong_lengths_or_encoding_error() {
        let mut writer = Parameters::new(1, 1, 4096).unwrap();
        writer.bytes_start(3, &context()).unwrap();
        writer.bytes_fragment(b"ab", &context()).unwrap();
        assert!(writer.bytes_end(&context()).is_err());
        assert!(writer.finish().is_err());
        let mut writer = Parameters::new(1, 1, 4096).unwrap();
        writer.text_start(Some(3), &context()).unwrap();
        writer.text_fragment("ab", &context()).unwrap();
        assert!(writer.text_end(&context()).is_err());
        assert!(writer.finish().is_err());
        let mut writer = Parameters::new(1, 1, 4096).unwrap();
        writer.text_start(Some(1), &context()).unwrap();
        assert!(writer.text_fragment("é", &context()).is_err());
        assert!(writer.finish().is_err());
        let mut ascii = context();
        ascii.codec = Codec::new(
            crate::charset::resolve(Some("ascii"), None)
                .unwrap()
                .charset,
        );
        let mut writer = Parameters::new(1, 1, 4096).unwrap();
        writer.text_start(Some(2), &ascii).unwrap();
        assert!(writer.text_fragment("é", &ascii).is_err());
        assert!(writer.finish().is_err());
    }

    #[test]
    fn temporal_target_truncation_precedes_native_admission_and_wide_fallback() {
        let mut writer = Parameters::new(1, 3, 4096).unwrap();
        writer
            .write(
                ScalarRef::Date(Date {
                    year: 10000,
                    month: 1,
                    day: 1,
                }),
                &context(),
            )
            .unwrap();
        writer
            .write(
                ScalarRef::Ticks {
                    value: 1,
                    unit: TimeUnit::Nanosecond,
                    multiplier: 1,
                    kind: TimeKind::DateTime,
                },
                &context(),
            )
            .unwrap();
        writer
            .write_calendar_components(
                CalendarComponents {
                    parts: &[b"2026", b"13", b"32", b"24", b"60", b"61"],
                    offset_seconds: None,
                },
                &context(),
            )
            .unwrap();
        let bytes = writer.finish().unwrap();
        assert_eq!(&bytes[12..18], &[253, 0, 12, 0, 253, 0]);
        assert_eq!(
            &bytes[18..],
            b"\x0b10000-01-01\x07\xb2\x07\x01\x01\x00\x00\x00\x132026-13-32 24:60:61"
        );
    }
}
