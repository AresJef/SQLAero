//! Exact native scalar formatting into the current owned SQL request.

use super::writer::{append, reserve};
use crate::protocol::framing::WireError;
use sqlaero_transcode::decimal::{Digits, Render};
use sqlaero_transcode::integer::validate_canonical_digits;
use sqlaero_transcode::number;
use sqlaero_transcode::stack::StackBuf;
use sqlaero_transcode::temporal::{
    Clock, Date, fixed_calendar, fixed_clock, shift_day, wide_clock, wide_date,
};

/// Necessary bit bound before formatting a signed value with at most 65 digits.
/// Values at this bit width still undergo the exact decimal-length check.
pub const MAX_INTEGER_BITS: u64 = 216;

/// A scalar cannot be represented under the approved SQL value contract.
#[derive(Debug, thiserror::Error)]
pub enum ScalarError {
    /// An accurate finite value exceeds the exact-number policy.
    #[error("{0}")]
    Range(&'static str),
    /// The request limit or native allocation failed.
    #[error(transparent)]
    Wire(#[from] WireError),
}

/// Write a compact integer without a temporary heap or Python string.
///
/// # Errors
/// Returns the actual request limit or reservation failure.
#[inline(always)]
pub fn integer<T: number::Integer>(
    output: &mut Vec<u8>,
    value: T,
    limit: usize,
) -> Result<(), WireError> {
    append(
        output,
        number::IntegerBuffer::new().format(value).as_bytes(),
        limit,
    )
}

const MAX_INTEGER_DIGITS: usize = 65;

fn integer_range() -> ScalarError {
    ScalarError::Range("integer exceeds the 65-digit exact SQL range")
}

/// A complete SQL integer is staged on the stack before either SQL target writes.
pub(crate) struct ExactInteger(StackBuf<66>);

impl ExactInteger {
    pub(crate) fn new(negative: bool, bit_len: Option<usize>) -> Result<Self, ScalarError> {
        if bit_len.is_some_and(|bits| bits > MAX_INTEGER_BITS as usize) {
            return Err(integer_range());
        }
        let mut text = StackBuf::new();
        if negative {
            text.push_str("-").map_err(|_| integer_range())?;
        }
        Ok(Self(text))
    }

    fn digits(&self) -> &[u8] {
        let bytes = self.0.as_bytes();
        bytes.strip_prefix(b"-").unwrap_or(bytes)
    }

    pub(crate) fn push(&mut self, ascii: &str) -> Result<(), ScalarError> {
        let digits = self.digits();
        if ascii.len() > MAX_INTEGER_DIGITS - digits.len() {
            return Err(integer_range());
        }
        validate_canonical_digits(!digits.is_empty(), digits == b"0", ascii)
            .map_err(WireError::Malformed)?;
        self.0.push_str(ascii).map_err(|_| integer_range())
    }

    pub(crate) fn finish(self) -> Result<StackBuf<66>, ScalarError> {
        if self.digits().is_empty() {
            return Err(WireError::Malformed("integer has no digits").into());
        }
        Ok(self.0)
    }
}

/// Write binary64 through the already selected native shortest formatter.
/// Nonfinite inputs are NULL; exponent-free text gains e0 to retain MySQL's
/// approximate-number category. The formatter preserves the sign of zero.
///
/// # Errors
/// Returns a request-buffer error.
pub fn float(output: &mut Vec<u8>, value: f64, limit: usize) -> Result<(), WireError> {
    let mut buffer = number::FloatBuffer::new();
    let (text, suffix) = float_parts(&mut buffer, value);
    reserve(output, text.len() + suffix.len(), limit)?;
    output.extend_from_slice(text);
    output.extend_from_slice(suffix);
    Ok(())
}

// The binary64 formatter uses at most 24 bytes; MySQL may append e0.
pub(crate) const FLOAT_SQL_MAX: usize = 26;

#[inline]
pub(crate) fn float_parts(buffer: &mut number::FloatBuffer, value: f64) -> (&[u8], &[u8]) {
    let Some(text) = buffer.format(value) else {
        return (b"NULL", b"");
    };
    let text = text.as_bytes();
    let suffix: &[u8] = if memchr::memchr2(b'e', b'E', text).is_none() {
        b"e0"
    } else {
        b""
    };
    (text, suffix)
}

/// Render an exact Decimal coefficient and exponent, preserving source scale.
/// Necessary precision and actual request capacity remain independent limits.
/// `digits` contains its nonnegative coefficient in most-significant order.
///
/// # Errors
/// Returns malformed digits, more than 65 necessary decimal places, or an
/// actual request-buffer failure. Target-column scale is a server decision.
pub fn decimal(
    output: &mut Vec<u8>,
    negative: bool,
    digits: Digits<'_>,
    exponent: i64,
    limit: usize,
) -> Result<(), ScalarError> {
    let header = digits
        .inspect(negative, exponent)
        .map_err(ScalarError::Range)?;
    let layout = decimal_layout(header)?;
    let mut render = Render::new(digits, layout).map_err(ScalarError::Range)?;
    reserve(output, layout.len(), limit)?;
    render.write_all::<128, ScalarError>(|chunk| {
        output.extend_from_slice(chunk);
        Ok(())
    })
}

/// Apply only MySQL's necessary-value precision policy, retaining source scale.
/// # Errors
/// Rejects nonfinite misuse, excessive necessary precision or output overflow.
pub fn decimal_layout(
    header: sqlaero_transcode::decimal::Header,
) -> Result<sqlaero_transcode::decimal::Layout, ScalarError> {
    use sqlaero_transcode::decimal::{Layout, Notation};
    if !header.is_zero() && header.category().is_none() {
        let point = header.digits() as i128 + i128::from(header.exponent());
        let fraction = (-i128::from(header.exponent()) - header.trailing() as i128).max(0);
        if point.max(0) + fraction > 65 {
            return Err(ScalarError::Range(
                "Decimal exceeds 65 necessary decimal places",
            ));
        }
    }
    Layout::new(header, Notation::Plain).map_err(ScalarError::Range)
}

const DAY_MICROS: i128 = 86_400_000_000;

/// Apply a validated offset shorter than a day using exact integer arithmetic.
/// Aware-input admission and the real tzinfo protocol remain at the boundary.
///
/// # Errors
/// Rejects invalid offsets, invalid dates when shifting, and year overflow.
pub fn utc(
    mut date: Date,
    clock: Clock,
    offset_micros: i128,
) -> Result<(Date, Clock), ScalarError> {
    if offset_micros.unsigned_abs() >= DAY_MICROS as u128 {
        return Err(ScalarError::Range(
            "utcoffset must be strictly between -24h and +24h",
        ));
    }
    let adjusted = clock.micros() - offset_micros;
    if !(0..DAY_MICROS).contains(&adjusted) {
        let (year, month, day) = shift_day(
            i128::from(date.year),
            date.month,
            date.day,
            adjusted >= DAY_MICROS,
        )
        .map_err(|sqlaero_transcode::temporal::Error::Range(message)| {
            ScalarError::Range(message)
        })?;
        date = Date {
            year: i32::try_from(year)
                .map_err(|_| ScalarError::Range("UTC calendar year exceeds its native range"))?,
            month,
            day,
        };
    }
    let value = adjusted.rem_euclid(DAY_MICROS);
    Ok((
        date,
        Clock {
            hour: (value / 3_600_000_000) as u8,
            minute: (value / 60_000_000 % 60) as u8,
            second: (value / 1_000_000 % 60) as u8,
            microsecond: (value % 1_000_000) as u32,
        },
    ))
}

pub(super) const FIXED_DATE_TIME_WIDTH: usize = 28;

/// Assemble a bounded date or datetime using the common decimal fields.
pub(super) fn fixed_date_time(
    text: &mut [u8; FIXED_DATE_TIME_WIDTH],
    year: i128,
    month: u8,
    day: u8,
    clock: Option<Clock>,
    quoted: bool,
) -> Option<usize> {
    let calendar = fixed_calendar(year, month, day)?;
    let mut end = usize::from(quoted);
    if quoted {
        text[0] = b'\'';
    }
    text[end..end + 10].copy_from_slice(&calendar);
    end += 10;
    if let Some(clock) = clock {
        text[end] = b' ';
        end += 1;
        end += fixed_clock(
            u128::from(clock.hour),
            clock.minute,
            clock.second,
            clock.microsecond,
            text[end..].first_chunk_mut::<15>()?,
        )?;
    }
    if quoted {
        text[end] = b'\'';
        end += 1;
    }
    Some(end)
}

fn temporal_width(_: sqlaero_transcode::stack::StackError) -> WireError {
    WireError::Malformed("temporal literal exceeds its native formatting bound")
}

/// Write a date, or a datetime when clock components are present.
///
/// # Errors
/// Returns a request-buffer error. The enclosing failed request is never sent.
pub fn date_time(
    output: &mut Vec<u8>,
    date: Date,
    clock: Option<Clock>,
    limit: usize,
) -> Result<(), WireError> {
    let year = i128::from(date.year);
    let mut literal = [0; FIXED_DATE_TIME_WIDTH];
    if let Some(width) = fixed_date_time(&mut literal, year, date.month, date.day, clock, true) {
        return append(output, &literal[..width], limit);
    }

    let mut literal = StackBuf::<64>::new();
    literal.push_byte(b'\'').map_err(temporal_width)?;
    wide_date(&mut literal, year, date.month, date.day).map_err(temporal_width)?;
    if let Some(clock) = clock {
        literal.push_byte(b' ').map_err(temporal_width)?;
        wide_clock(
            &mut literal,
            u128::from(clock.hour),
            clock.minute,
            clock.second,
            clock.microsecond,
        )
        .map_err(temporal_width)?;
    }
    literal.push_byte(b'\'').map_err(temporal_width)?;
    append(output, literal.as_bytes(), limit)
}

/// Write a native clock without consulting or applying any time-zone metadata.
///
/// # Errors
/// Returns a request-buffer error.
pub fn time(output: &mut Vec<u8>, clock: Clock, limit: usize) -> Result<(), WireError> {
    if clock.minute >= 60 || clock.second >= 60 || clock.microsecond >= 1_000_000 {
        return duration(output, clock.micros(), limit);
    }
    clock_literal(
        output,
        false,
        u128::from(clock.hour),
        clock.minute,
        clock.second,
        clock.microsecond,
        limit,
    )
}

/// Write signed duration microseconds, including the full Python timedelta
/// range, without narrowing into i64 or applying MySQL column-range clipping.
///
/// # Errors
/// Returns a request-buffer error.
pub fn duration(output: &mut Vec<u8>, micros: i128, limit: usize) -> Result<(), WireError> {
    const HOUR_MICROS: u64 = 3_600_000_000;
    const SECOND_MICROS: u32 = 1_000_000;
    let magnitude = micros.unsigned_abs();
    // The remainder fits in u32 on both paths. Most inputs can use one
    // machine word for quotient and remainder; wider values stay exact.
    let (hours, within_hour) = if let Ok(magnitude) = u64::try_from(magnitude) {
        (
            u128::from(magnitude / HOUR_MICROS),
            (magnitude % HOUR_MICROS) as u32,
        )
    } else {
        let hour_micros = u128::from(HOUR_MICROS);
        (magnitude / hour_micros, (magnitude % hour_micros) as u32)
    };
    let whole_seconds = within_hour / SECOND_MICROS;
    clock_literal(
        output,
        micros < 0,
        hours,
        (whole_seconds / 60) as u8,
        (whole_seconds % 60) as u8,
        within_hour % SECOND_MICROS,
        limit,
    )
}

/// Format a fixed-width clock after truncation, suppressing negative zero.
pub(super) fn fixed_clock_literal(
    text: &mut [u8; FIXED_DATE_TIME_WIDTH],
    negative: bool,
    hours: u128,
    minutes: u8,
    seconds: u8,
    micros: u32,
    quoted: bool,
) -> Option<usize> {
    let mut end = usize::from(quoted);
    if quoted {
        text[0] = b'\'';
    }
    if negative && (hours != 0 || minutes != 0 || seconds != 0 || micros != 0) {
        text[end] = b'-';
        end += 1;
    }
    end += fixed_clock(
        hours,
        minutes,
        seconds,
        micros,
        text[end..].first_chunk_mut::<15>()?,
    )?;
    if quoted {
        text[end] = b'\'';
        end += 1;
    }
    Some(end)
}

fn clock_literal(
    output: &mut Vec<u8>,
    negative: bool,
    hours: u128,
    minutes: u8,
    seconds: u8,
    micros: u32,
    limit: usize,
) -> Result<(), WireError> {
    let mut literal = [0; FIXED_DATE_TIME_WIDTH];
    if let Some(width) = fixed_clock_literal(
        &mut literal,
        negative,
        hours,
        minutes,
        seconds,
        micros,
        true,
    ) {
        return append(output, &literal[..width], limit);
    }

    let mut literal = StackBuf::<64>::new();
    literal.push_byte(b'\'').map_err(temporal_width)?;
    if negative {
        literal.push_byte(b'-').map_err(temporal_width)?;
    }
    wide_clock(&mut literal, hours, minutes, seconds, micros).map_err(temporal_width)?;
    literal.push_byte(b'\'').map_err(temporal_width)?;
    append(output, literal.as_bytes(), limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_literal_retains_full_precision_across_machine_word_boundary() {
        for (micros, expected) in [
            (3_661_234_567, "'01:01:01.234567'"),
            (u64::MAX as i128, "'5124095576:01:49.551615'"),
            (-(u64::MAX as i128), "'-5124095576:01:49.551615'"),
            (u64::MAX as i128 + 1, "'5124095576:01:49.551616'"),
            (-(u64::MAX as i128 + 1), "'-5124095576:01:49.551616'"),
        ] {
            let mut output = Vec::new();
            duration(&mut output, micros, 128).unwrap();
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn datetime_literal_preserves_microseconds_and_atomic_limits() {
        let date = Date {
            year: 2024,
            month: 2,
            day: 29,
        };
        let clock = Clock {
            hour: 23,
            minute: 59,
            second: 58,
            microsecond: 7,
        };
        for (clock, expected) in [
            (clock, "x'2024-02-29 23:59:58.000007'"),
            (
                Clock {
                    microsecond: 0,
                    ..clock
                },
                "x'2024-02-29 23:59:58'",
            ),
        ] {
            for capacity in [1, expected.len()] {
                let mut output = Vec::with_capacity(capacity);
                output.push(b'x');
                date_time(&mut output, date, Some(clock), expected.len()).unwrap();
                assert_eq!(output, expected.as_bytes());
            }
        }

        let mut limited = Vec::with_capacity(29);
        limited.push(b'x');
        assert!(matches!(
            date_time(&mut limited, date, Some(clock), 14),
            Err(WireError::Limit {
                required: 29,
                limit: 14
            })
        ));
        assert_eq!(limited, b"x");
    }

    #[test]
    fn clock_block_preserves_fraction_wide_hours_and_request_limit_diagnostics() {
        for (micros, expected) in [
            (-99 * 3_600_000_000 - 1, "'-99:00:00.000001'"),
            (100 * 3_600_000_000, "'100:00:00'"),
            (1_234_567, "'00:00:01.234567'"),
        ] {
            let mut output = Vec::new();
            duration(&mut output, micros, expected.len()).unwrap();
            assert_eq!(output, expected.as_bytes());
        }
        let mut limited = Vec::new();
        assert!(matches!(
            duration(&mut limited, 1_234_567, 13),
            Err(WireError::Limit {
                required: 17,
                limit: 13
            })
        ));
        assert!(limited.is_empty());
    }

    #[test]
    fn calendar_prefix_preserves_wide_years_and_request_limit_diagnostics() {
        let date = Date {
            year: 0,
            month: 1,
            day: 9,
        };
        let mut exact = b"x".to_vec();
        date_time(&mut exact, date, None, 13).unwrap();
        assert_eq!(exact, b"x'0000-01-09'");

        let mut limited = b"x".to_vec();
        assert!(matches!(
            date_time(&mut limited, date, None, 12),
            Err(WireError::Limit {
                required: 13,
                limit: 12
            })
        ));
        assert_eq!(limited, b"x");

        let mut wide = Vec::new();
        date_time(
            &mut wide,
            Date {
                year: 10_000,
                ..date
            },
            None,
            13,
        )
        .unwrap();
        assert_eq!(wide, b"'10000-01-09'");
    }

    #[test]
    fn temporal_minimum_width_keeps_values_wider_than_two_digits() {
        for value in [0_u8, 9, 10, 59, 99, 100, 255] {
            let mut output = Vec::new();
            date_time(
                &mut output,
                Date {
                    year: 2024,
                    month: 1,
                    day: 1,
                },
                Some(Clock {
                    hour: value,
                    minute: value,
                    second: value,
                    microsecond: 1,
                }),
                128,
            )
            .unwrap();
            let expected = format!("'2024-01-01 {value:02}:{value:02}:{value:02}.000001'");
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn decimal_scale_and_necessary_value_precision_are_independent() {
        for (digits, exp, expected) in [
            (&[1, 2, 3, 4, 5, 6, 0, 0][..], -4, "1234.5600"),
            (&[1][..], -3, "0.001"),
            (&[1][..], 3, "1000"),
            (&[0][..], i64::MAX, "0"),
        ] {
            let mut out = Vec::new();
            decimal(&mut out, false, Digits::Values(digits), exp, 1024).unwrap();
            assert_eq!(out, expected.as_bytes());
        }
        let mut high_scale = Vec::new();
        decimal(&mut high_scale, false, Digits::Values(&[1]), -65, 1024).unwrap();
        assert_eq!(high_scale, format!("0.{}1", "0".repeat(64)).as_bytes());
        assert!(decimal(&mut Vec::new(), false, Digits::Values(&[1]), -66, 1024).is_err());
        assert!(decimal(&mut Vec::new(), false, Digits::Values(&[1]), 65, 1024).is_err());
        assert!(decimal(&mut Vec::new(), false, Digits::Values(&[1]), i64::MIN, 1024).is_err());
    }

    #[test]
    fn decimal_reserves_the_complete_literal_before_rendering_any_chunks() {
        let mut output = b"prefix".to_vec();
        let digits = Digits::Ascii(b"0", b"");
        assert!(matches!(
            decimal(&mut output, false, digits, -300, 150),
            Err(ScalarError::Wire(WireError::Limit {
                required: 308,
                limit: 150,
            }))
        ));
        assert_eq!(output, b"prefix");
        decimal(&mut output, false, digits, -300, 308).unwrap();
        assert_eq!(output, format!("prefix0.{}", "0".repeat(300)).as_bytes());
    }

    #[test]
    fn utc_crosses_year_zero_and_checks_both_native_year_limits() {
        let midnight = Clock {
            hour: 0,
            minute: 0,
            second: 0,
            microsecond: 0,
        };
        let new_year = Date {
            year: 0,
            month: 1,
            day: 1,
        };
        let (date, clock) = utc(new_year, midnight, 1).unwrap();
        let mut output = Vec::new();
        date_time(&mut output, date, Some(clock), 128).unwrap();
        assert_eq!(output, b"'-0001-12-31 23:59:59.999999'");

        let end_of_year = Date {
            year: i32::MAX,
            month: 12,
            day: 31,
        };
        let last = Clock {
            hour: 23,
            minute: 59,
            second: 59,
            microsecond: 999_999,
        };
        for (date, clock, offset) in [
            (
                Date {
                    year: i32::MIN,
                    ..new_year
                },
                midnight,
                1,
            ),
            (end_of_year, last, -1),
        ] {
            assert!(matches!(
                utc(date, clock, offset),
                Err(ScalarError::Range(
                    "UTC calendar year exceeds its native range"
                ))
            ));
        }
    }

    #[test]
    fn utc_arithmetic_keeps_fractional_offsets_and_calendar_endpoints() {
        let date = Date {
            year: 1,
            month: 1,
            day: 1,
        };
        let clock = Clock {
            hour: 0,
            minute: 30,
            second: 0,
            microsecond: 1,
        };
        let (date, clock) = utc(date, clock, 3_600_000_001).unwrap();
        let mut out = Vec::new();
        date_time(&mut out, date, Some(clock), 100).unwrap();
        assert_eq!(out, b"'0000-12-31 23:30:00'");
        let mut out = Vec::new();
        duration(&mut out, -999_999_999i128 * DAY_MICROS + 1, 100).unwrap();
        assert_eq!(out, b"'-23999999975:59:59.999999'");
    }
}
