//! Native COM_STMT request encoding and prepare-response validation.

use crate::bind::value::{CalendarComponents, ValueError, mysql_components};
use crate::bind::{Context, scalar, temporal, writer};
use crate::protocol::framing::{MAX_MESSAGE_PAYLOAD, WireError};
use sqlaero_transcode::temporal::{Value as Temporal, month_days};
use sqlaero_transcode::value::{Consumer, ScalarRef};

/// One current EXECUTE payload, written directly from native adapted values.
pub struct Parameters {
    output: Vec<u8>,
    limit: usize,
    expected: usize,
    position: usize,
    types: usize,
    fragment: Option<Fragment>,
    failed: bool,
}

enum Fragment {
    Text {
        prefix: usize,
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
            fragment: None,
            failed: false,
        })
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
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), ValueError> {
        writer::append(&mut self.output, bytes, self.limit)?;
        Ok(())
    }

    fn ready(&self) -> Result<(), ValueError> {
        if self.failed || self.fragment.is_some() || self.position >= self.expected {
            return Err(WireError::Malformed("invalid prepared parameter writer state").into());
        }
        Ok(())
    }

    fn begin_text(
        &mut self,
        utf8_length: Option<usize>,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.ready()?;
        let prefix = self.output.len();
        // The marker carries the actual encoded byte count, filled at end.
        // MySQL net_field_length_ll accepts this fixed length-integer form;
        // it avoids an unbounded whole-value move after chunked conversion.
        let header_width = if context.codec.is_utf8() && utf8_length.is_some_and(|len| len < 251) {
            self.append(&[0])?;
            1
        } else {
            self.append(&[254, 0, 0, 0, 0, 0, 0, 0, 0])?;
            9
        };
        self.fragment = Some(Fragment::Text {
            prefix,
            header_width,
            expected: utf8_length,
            written: 0,
        });
        Ok(())
    }

    fn append_text(&mut self, value: &str, context: &Context) -> Result<(), ValueError> {
        let Some(Fragment::Text {
            expected, written, ..
        }) = &self.fragment
        else {
            return Err(WireError::Malformed("text fragment without a text parameter").into());
        };
        let next = written
            .checked_add(value.len())
            .filter(|next| expected.is_none_or(|expected| *next <= expected))
            .ok_or(WireError::Malformed("text parameter source length changed"))?;
        context.codec.encode(value, &mut self.output, self.limit)?;
        if let Some(Fragment::Text { written, .. }) = &mut self.fragment {
            *written = next;
        }
        Ok(())
    }

    fn finish_text(&mut self) -> Result<(), ValueError> {
        let Some(Fragment::Text {
            prefix,
            header_width,
            expected,
            written,
        }) = self.fragment
        else {
            return Err(WireError::Malformed("text end without a text parameter").into());
        };
        if expected.is_some_and(|expected| written != expected) {
            return Err(WireError::Malformed("incomplete prepared text parameter").into());
        }
        let length = self.output.len() - prefix - header_width;
        if header_width == 9 {
            self.output[prefix + 1..prefix + 9].copy_from_slice(&(length as u64).to_le_bytes());
        } else if length < 251 {
            self.output[prefix] = length as u8;
        } else {
            // The compact path has a bounded source. If callers supply a
            // different codec for fragments, use the actual encoded length.
            let (header, width) = length_prefix(length);
            writer::reserve(&mut self.output, width - 1, self.limit)?;
            let end = self.output.len();
            self.output.resize(end + width - 1, 0);
            self.output.copy_within(prefix + 1..end, prefix + width);
            self.output[prefix..prefix + width].copy_from_slice(&header[..width]);
        }
        self.fragment = None;
        Ok(())
    }

    fn begin_bytes(&mut self, length: usize) -> Result<(), ValueError> {
        self.ready()?;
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
        if length < 251 {
            writer::reserve(&mut self.output, length + 1, self.limit)?;
            self.output.push(length as u8);
            return Ok(());
        }
        let (prefix, width) = length_prefix(length);
        let total = width.checked_add(length).ok_or(WireError::Limit {
            required: usize::MAX,
            limit: self.limit,
        })?;
        writer::reserve(&mut self.output, total, self.limit)?;
        self.output.extend_from_slice(&prefix[..width]);
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<(), ValueError> {
        self.bytes_prefix(bytes.len())?;
        self.output.extend_from_slice(bytes);
        Ok(())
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
            } if normal_date(year, month, day)
                && second < 86_400
                && nanosecond.is_multiple_of(1000)
                && nanosecond < 1_000_000_000 =>
            {
                let micros = nanosecond / 1000;
                self.append(&[
                    if micros == 0 { 7 } else { 11 },
                    year as u8,
                    (year >> 8) as u8,
                    month,
                    day,
                    (second / 3600) as u8,
                    (second / 60 % 60) as u8,
                    (second % 60) as u8,
                ])?;
                if micros != 0 {
                    self.append(&micros.to_le_bytes())?;
                }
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
            } if second <= 3_020_399 && nanosecond < 1_000_000_000 => {
                self.native_duration(negative, second, nanosecond / 1000)?;
                return Ok(11);
            }
            _ => (),
        }
        let text = temporal::stamp(value, false)?;
        if text.len() > self.limit {
            return Err(WireError::Limit {
                required: text.len(),
                limit: self.limit,
            }
            .into());
        }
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
        // Near the limit, preserve the previous first failing component.
        if self.limit.saturating_sub(self.output.len()) < width {
            self.append(&wire[..2])?;
            self.append(&wire[2..6])?;
            self.append(&wire[6..9])?;
            return self.append(&wire[9..width]);
        }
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
                use sqlaero_transcode::decimal::Render;
                let header = digits
                    .inspect(negative, exponent)
                    .map_err(scalar::ScalarError::Range)?;
                let layout = scalar::decimal_layout(header)?;
                let mut render = Render::new(digits, layout).map_err(scalar::ScalarError::Range)?;
                self.begin_bytes(layout.len())?;
                let mut chunk = [0; 128];
                loop {
                    let n = render.read(&mut chunk);
                    if n == 0 {
                        break;
                    }
                    self.append_bytes(&chunk[..n])?;
                }
                self.finish_bytes()?;
                246
            }
            ScalarRef::Bytes(value) => {
                self.bytes(value)?;
                252
            }
            ScalarRef::Text(value) => {
                self.begin_text(Some(value.len()), context)?;
                self.append_text(value, context)?;
                self.finish_text()?;
                253
            }
            ScalarRef::Uuid(value) => {
                let text = sqlaero_transcode::identifier::UuidText::new(value);
                self.begin_text(Some(36), context)?;
                self.append_text(text.as_str(), context)?;
                self.finish_text()?;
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
                    nanosecond: clock.microsecond * 1000,
                })?
            }
            ScalarRef::Time { clock, .. } => self.temporal(Temporal::Clock {
                negative: false,
                second: u128::from(clock.hour) * 3600
                    + u128::from(clock.minute) * 60
                    + u128::from(clock.second),
                nanosecond: clock.microsecond * 1000,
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
            let native = parts.iter().zip(&mut values).all(|(part, target)| {
                if part.is_empty() {
                    return false;
                }
                let Some(value) = part.iter().try_fold(0_u32, |value, digit| {
                    if !digit.is_ascii_digit() {
                        return None;
                    }
                    value.checked_mul(10)?.checked_add(u32::from(digit - b'0'))
                }) else {
                    return false;
                };
                *target = value;
                true
            });
            if native
                && normal_date(
                    i128::from(values[0]),
                    values[1].min(255) as u8,
                    values[2].min(255) as u8,
                )
                && values[1] <= 12
                && values[2] <= 31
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
                let (prefix, width) = length_prefix(length);
                self.append(&prefix[..width])?;
                temporal::write_components_text(&mut self.output, *parts, self.limit)?;
                253
            }
        };
        Ok((kind, false))
    }

    #[inline]
    fn write_encoded(
        &mut self,
        encode: impl FnOnce(&mut Self) -> Result<(u8, bool), ValueError>,
    ) -> Result<(), ValueError> {
        if let Err(error) = self.ready() {
            self.failed = true;
            return Err(error);
        }
        let start = self.output.len();
        match encode(self) {
            Ok((kind, unsigned)) => {
                self.complete(kind, unsigned);
                Ok(())
            }
            Err(error) => {
                self.output.truncate(start);
                self.fragment = None;
                self.failed = true;
                Err(error)
            }
        }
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
        let result = (|| {
            self.ready()?;
            self.fragment = Some(Fragment::Integer(scalar::ExactInteger::new(
                negative, bit_len,
            )?));
            Ok(())
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn integer_fragment(&mut self, ascii: &str, _: &Context) -> Result<(), ValueError> {
        let result = match &mut self.fragment {
            Some(Fragment::Integer(integer)) if !self.failed => {
                integer.push(ascii).map_err(Into::into)
            }
            _ => Err(WireError::Malformed("integer fragment without an active parameter").into()),
        };
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn integer_end(&mut self, _: &Context) -> Result<(), ValueError> {
        let result = (|| {
            if self.failed || !matches!(self.fragment, Some(Fragment::Integer(_))) {
                return Err(WireError::Malformed("integer end without an active parameter").into());
            }
            let Some(Fragment::Integer(integer)) = self.fragment.take() else {
                return Err(WireError::Malformed("integer end without an active parameter").into());
            };
            let text = integer.finish()?;
            if text.len() > self.limit {
                return Err(WireError::Limit {
                    required: text.len(),
                    limit: self.limit,
                }
                .into());
            }
            self.bytes(text.as_bytes())?;
            self.complete(246, false);
            Ok(())
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn decimal_start(
        &mut self,
        header: sqlaero_transcode::decimal::Header,
        context: &Context,
    ) -> Result<Option<sqlaero_transcode::decimal::Layout>, ValueError> {
        let result = (|| {
            if header.category().is_some() {
                self.write(ScalarRef::Null, context)?;
                return Ok(None);
            }
            let layout = scalar::decimal_layout(header)?;
            self.begin_bytes(layout.len())?;
            self.fragment = Some(Fragment::Decimal {
                remaining: layout.len(),
            });
            Ok(Some(layout))
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    fn decimal_fragment(&mut self, ascii: &str, _: &Context) -> Result<(), ValueError> {
        let result = (|| {
            let Some(Fragment::Decimal { remaining }) = self.fragment else {
                return Err(
                    WireError::Malformed("decimal fragment without a decimal parameter").into(),
                );
            };
            if self.failed {
                return Err(WireError::Malformed("failed prepared decimal writer").into());
            }
            let remaining = remaining
                .checked_sub(ascii.len())
                .ok_or(WireError::Malformed("decimal source length changed"))?;
            self.output.extend_from_slice(ascii.as_bytes());
            self.fragment = Some(Fragment::Decimal { remaining });
            Ok(())
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    fn decimal_end(&mut self, _: &Context) -> Result<(), ValueError> {
        if self.failed || !matches!(self.fragment, Some(Fragment::Decimal { remaining: 0 })) {
            self.failed = true;
            return Err(WireError::Malformed("incomplete prepared decimal parameter").into());
        }
        self.fragment = None;
        self.complete(246, false);
        Ok(())
    }

    fn text_start(
        &mut self,
        utf8_length: Option<usize>,
        context: &Context,
    ) -> Result<(), ValueError> {
        let result = self.begin_text(utf8_length, context);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn text_fragment(&mut self, value: &str, context: &Context) -> Result<(), ValueError> {
        let result = if self.failed {
            Err(WireError::Malformed("failed prepared parameter writer").into())
        } else {
            self.append_text(value, context)
        };
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn text_end(&mut self, _: &Context) -> Result<(), ValueError> {
        let result = if self.failed {
            Err(WireError::Malformed("failed prepared parameter writer").into())
        } else {
            self.finish_text()
        };
        match result {
            Ok(()) => {
                self.complete(253, false);
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    fn bytes_start(&mut self, length: usize, _: &Context) -> Result<(), ValueError> {
        let result = self.begin_bytes(length);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn bytes_fragment(&mut self, value: &[u8], _: &Context) -> Result<(), ValueError> {
        let result = if self.failed {
            Err(WireError::Malformed("failed prepared parameter writer").into())
        } else {
            self.append_bytes(value)
        };
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn bytes_end(&mut self, _: &Context) -> Result<(), ValueError> {
        let result = if self.failed {
            Err(WireError::Malformed("failed prepared parameter writer").into())
        } else {
            self.finish_bytes()
        };
        match result {
            Ok(()) => {
                self.complete(252, false);
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
}

fn normal_date(year: i128, month: u8, day: u8) -> bool {
    (1000..=9999).contains(&year)
        && (1..=12).contains(&month)
        && day != 0
        && day <= month_days(year, month)
}

fn length_prefix(length: usize) -> ([u8; 9], usize) {
    let mut prefix = [0; 9];
    let bytes = (length as u64).to_le_bytes();
    let width = match length {
        0..=250 => {
            prefix[0] = length as u8;
            return (prefix, 1);
        }
        251..=65535 => 3,
        65536..=16777215 => 4,
        _ => 9,
    };
    prefix[0] = match width {
        3 => 252,
        4 => 253,
        _ => 254,
    };
    prefix[1..width].copy_from_slice(&bytes[..width - 1]);
    (prefix, width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charset::codec::Codec;
    use sqlaero_transcode::temporal::{Clock, Date, TimeKind, TimeUnit};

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
