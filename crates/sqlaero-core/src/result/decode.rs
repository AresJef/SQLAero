//! Native field parsing; final Python objects belong to the output boundary.

use crate::charset::output::OutputCodec;
use sqlaero_transcode::temporal::{Clock, Date, month_days};

/// One prepared native action for a non-NULL field.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// Strict signed/unsigned integer width.
    Integer {
        /// Actual unsigned metadata flag.
        unsigned: bool,
        /// Actual storage width in bits.
        bits: u8,
    },
    /// MySQL FLOAT, stored as binary32 on the binary wire.
    Float32,
    /// MySQL DOUBLE, stored as binary64 on the binary wire.
    Float64,
    /// MySQL SRID-prefixed geometry.
    Geometry,
    /// Variable-length little-endian binary32 vector.
    Vector,
    /// MySQL YEAR: zero or a stored year from 1901 through 2155.
    Year,
    /// Exact Decimal construction from original ASCII text.
    Decimal {
        /// Keep exact Decimal rather than directly producing binary64.
        exact: bool,
    },
    /// Final independent Python bytes.
    Bytes,
    /// Direct unsigned BIT integer with its declared width.
    Bit {
        /// Actual declared bit width.
        width: u32,
        /// Produce int when true, otherwise preserve independent bytes.
        integer: bool,
    },
    /// Known encoded text.
    Text,
    /// Ordered SET text members.
    Set,
    /// One complete JSON value through the selected native parser.
    Json,
    /// Calendar date, with approved strict/fallback behavior.
    Date {
        /// Reject content that cannot become date, rather than retaining text.
        strict: bool,
    },
    /// Naive datetime, with approved strict/fallback behavior.
    Datetime {
        /// Reject content that cannot become datetime, rather than retaining text.
        strict: bool,
    },
    /// Exact duration or representable nonnegative clock time.
    Time {
        /// Return the full timedelta instead of a representable clock time.
        duration: bool,
    },
    /// A NULL-type column must not invent non-NULL data.
    Null,
}

/// Prepared from real metadata and one execute-time policy snapshot.
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    /// Concrete action; field loops do not repeat schema classification.
    pub kind: Kind,
    /// Actual encoding for applicable text, including converted JSON results.
    pub text: OutputCodec,
    /// Applicable text recovery, never a JSON repair option.
    pub strict_text: bool,
    /// Actual temporal field precision when confirmed in the range 0..=6.
    /// None is unavailable metadata, never an inferred zero precision.
    pub fractional_seconds_precision: Option<u8>,
}
impl Plan {
    /// Prepare once per result column. Unknown semantic types remain bytes;
    /// unknown text encodings stay explicit and fail only when decoding data.
    #[must_use]
    pub fn new(
        type_code: u8,
        flags: u16,
        collation_id: u16,
        length: u32,
        options: Options,
    ) -> Self {
        use mysql_common::constants::ColumnFlags;
        let unsigned = flags & ColumnFlags::UNSIGNED_FLAG.bits() != 0;
        let kind = match type_code {
            1 => Kind::Integer { unsigned, bits: 8 },
            2 => Kind::Integer { unsigned, bits: 16 },
            3 => Kind::Integer { unsigned, bits: 32 },
            8 => Kind::Integer { unsigned, bits: 64 },
            9 => Kind::Integer { unsigned, bits: 24 },
            13 => Kind::Year,
            4 => Kind::Float32,
            5 => Kind::Float64,
            255 if options.decode_geometry => Kind::Geometry,
            242 if options.decode_vector => Kind::Vector,
            0 | 246 => Kind::Decimal {
                exact: options.use_decimal,
            },
            6 => Kind::Null,
            7 | 12 | 17 | 18 => Kind::Datetime {
                strict: options.decode_date_strict,
            },
            10 | 14 => Kind::Date {
                strict: options.decode_date_strict,
            },
            11 | 19 => Kind::Time {
                duration: options.use_timedelta,
            },
            16 => Kind::Bit {
                width: length,
                integer: options.decode_bit,
            },
            245 => {
                if options.decode_json {
                    Kind::Json
                } else {
                    Kind::Text
                }
            }
            248 => {
                if options.decode_set {
                    Kind::Set
                } else {
                    Kind::Text
                }
            }
            247 => Kind::Text,
            15 | 249..=254 => {
                if flags & ColumnFlags::SET_FLAG.bits() != 0 {
                    if options.decode_set {
                        Kind::Set
                    } else {
                        Kind::Text
                    }
                } else if flags & ColumnFlags::ENUM_FLAG.bits() != 0 {
                    Kind::Text
                } else if collation_id == 63 {
                    Kind::Bytes
                } else {
                    Kind::Text
                }
            }
            _ => Kind::Bytes,
        };
        // Numeric and calendar text uses the protocol's ASCII representation,
        // even when character_set_results converts metadata or normal strings.
        // A calendar fallback must retain these original bytes in that format.
        let text = if matches!(
            kind,
            Kind::Decimal { .. } | Kind::Date { .. } | Kind::Datetime { .. }
        ) {
            OutputCodec::ascii()
        } else if type_code == 245 && collation_id == 63 {
            OutputCodec::utf8()
        } else {
            match collation_id {
                11 | 65 => OutputCodec::ascii(),
                45 | 46 | 255 => OutputCodec::utf8(),
                _ => OutputCodec::for_collation(collation_id),
            }
        };
        Self {
            kind,
            text,
            strict_text: options.decode_text_strict,
            fractional_seconds_precision: None,
        }
    }
    /// Retain real column decimals for native temporal rendering, without
    /// inventing a precision from the received microsecond value.
    #[must_use]
    pub const fn with_decimals(mut self, decimals: u8) -> Self {
        if matches!(self.kind, Kind::Datetime { .. } | Kind::Time { .. }) && decimals <= 6 {
            self.fractional_seconds_precision = Some(decimals);
        }
        self
    }
}

/// Immutable execute-time output policy. Public setters validate exact bools;
/// native field decoding never interprets Python truthiness or current state.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Decode GEOMETRY fields instead of preserving raw bytes.
    pub decode_geometry: bool,
    /// Decode VECTOR fields instead of preserving raw bytes.
    pub decode_vector: bool,
    /// Decode actual JSON fields into their final Python value.
    pub decode_json: bool,
    /// Split actual SET text into an ordered tuple, preserving empty members.
    pub decode_set: bool,
    /// Decode BIT directly as an unsigned integer.
    pub decode_bit: bool,
    /// Preserve exact Decimal scale instead of parsing directly to binary64.
    pub use_decimal: bool,
    /// Preserve the entire TIME duration, instead of requiring a clock time.
    pub use_timedelta: bool,
    /// Reject invalid text instead of applicable surrogateescape recovery.
    pub decode_text_strict: bool,
    /// Reject unrepresentable dates instead of returning the original text.
    pub decode_date_strict: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            decode_geometry: false,
            decode_vector: false,
            decode_json: false,
            decode_set: false,
            decode_bit: false,
            use_decimal: true,
            use_timedelta: true,
            decode_text_strict: true,
            decode_date_strict: true,
        }
    }
}

/// A supported field's actual content failure, not a fallback to raw bytes.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("{0}")]
pub struct ContentError(pub &'static str);

/// Parsed exact integer without a string, float or generic value tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integer {
    /// A signed integer, including the exact i64 minimum.
    Signed(i64),
    /// An unsigned integer through the exact u64 maximum.
    Unsigned(u64),
}

/// Read actual signed/unsigned MySQL integer width from canonical ASCII data.
/// Leading zeroes used by ZEROFILL do not change the value.
///
/// # Errors
/// Rejects missing/non-digit text, negative unsigned values and real overflow.
pub fn integer(data: &[u8], unsigned: bool, bits: u8) -> Result<Integer, ContentError> {
    if bits == 0 || bits > 64 {
        return Err(ContentError("invalid integer column width"));
    }
    let (negative, digits) = match data.first() {
        Some(b'-') if !unsigned => (true, &data[1..]),
        Some(b'+') => (false, &data[1..]),
        _ => (false, data),
    };
    if digits.is_empty() {
        return Err(ContentError("empty MySQL integer value"));
    }
    let mut magnitude = 0_u64;
    for byte in digits {
        if !byte.is_ascii_digit() {
            return Err(ContentError("invalid MySQL integer text"));
        }
        magnitude = magnitude
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            .ok_or(ContentError("MySQL integer exceeds its declared range"))?;
    }
    if unsigned {
        let max = if bits == 64 {
            u64::MAX
        } else {
            (1_u64 << bits) - 1
        };
        if magnitude > max {
            return Err(ContentError(
                "unsigned MySQL integer exceeds its declared range",
            ));
        }
        Ok(Integer::Unsigned(magnitude))
    } else {
        let bound = 1_u64 << (bits - 1);
        if magnitude > bound || (!negative && magnitude == bound) {
            return Err(ContentError(
                "signed MySQL integer exceeds its declared range",
            ));
        }
        let value = if negative {
            if magnitude == 1_u64 << 63 {
                i64::MIN
            } else {
                -(magnitude as i64)
            }
        } else {
            magnitude as i64
        };
        Ok(Integer::Signed(value))
    }
}

/// Parse an ASCII YEAR field.
///
/// # Errors
/// Rejects invalid integer text and years outside the stored domain.
pub fn year(data: &[u8]) -> Result<u16, ContentError> {
    year_value(integer(data, true, 16)?)
}

/// Check a native YEAR field with either signedness.
///
/// # Errors
/// Only zero and 1901 through 2155 are representable.
pub fn year_value(value: Integer) -> Result<u16, ContentError> {
    let year = match value {
        Integer::Signed(n) => i128::from(n),
        Integer::Unsigned(n) => i128::from(n),
    };
    match year {
        0 | 1901..=2155 => Ok(year as u16),
        _ => Err(ContentError("YEAR result exceeds the MySQL YEAR range")),
    }
}

/// Check the declared storage domain, including four-byte wire INT24 values.
///
/// # Errors
/// Rejects mismatched signedness, unsupported widths and out-of-range values.
pub fn binary_integer(value: Integer, unsigned: bool, bits: u8) -> Result<Integer, ContentError> {
    if !matches!(bits, 8 | 16 | 24 | 32 | 64) {
        return Err(ContentError("invalid integer column width"));
    }
    match (value, unsigned) {
        (Integer::Signed(n), false) => {
            let bound = 1_i128 << (bits - 1);
            if !(-bound..bound).contains(&i128::from(n)) {
                return Err(ContentError(
                    "signed MySQL integer exceeds its declared range",
                ));
            }
        }
        (Integer::Unsigned(n), true) => {
            if u128::from(n) >= 1_u128 << bits {
                return Err(ContentError(
                    "unsigned MySQL integer exceeds its declared range",
                ));
            }
        }
        _ => return Err(ContentError("inconsistent binary integer signedness")),
    }
    Ok(value)
}

/// Parse FLOAT text directly at binary32 precision.
///
/// # Errors
/// Rejects invalid text and non-finite results.
pub fn float32(data: &[u8]) -> Result<f32, ContentError> {
    finite_f32(
        std::str::from_utf8(data)
            .map_err(|_| ContentError("non-ASCII MySQL floating text"))?
            .parse()
            .map_err(|_| ContentError("invalid MySQL floating text"))?,
    )
}

/// Preserve finite binary32 values, including signed zero.
///
/// # Errors
/// Rejects NaNs and infinities.
pub fn finite_f32(value: f32) -> Result<f32, ContentError> {
    value
        .is_finite()
        .then_some(value)
        .ok_or(ContentError("non-finite MySQL floating result"))
}

/// Preserve finite binary64 values, including signed zero.
///
/// # Errors
/// Rejects NaNs and infinities.
pub fn finite_f64(value: f64) -> Result<f64, ContentError> {
    value
        .is_finite()
        .then_some(value)
        .ok_or(ContentError("non-finite MySQL floating result"))
}

/// Correctly rounded binary64 from the complete received numeric text.
/// FLOAT is deliberately not quantized back to f32; signed underflow remains.
///
/// # Errors
/// Rejects invalid text, overflow and abnormal NaN/Infinity results.
pub fn float(data: &[u8]) -> Result<f64, ContentError> {
    let value: f64 = std::str::from_utf8(data)
        .map_err(|_| ContentError("non-ASCII MySQL floating text"))?
        .parse()
        .map_err(|_| ContentError("invalid MySQL floating text"))?;
    finite_f64(value)
}

/// Validate Decimal text while preserving its sign, trailing zeroes and scale.
/// The output boundary passes this exact ASCII field to Decimal once.
///
/// # Errors
/// Rejects non-decimal syntax; no exponent/NaN/Infinity extension is admitted.
pub fn decimal(data: &[u8]) -> Result<(), ContentError> {
    let data = if matches!(data.first(), Some(b'-' | b'+')) {
        &data[1..]
    } else {
        data
    };
    // Grammar validation still examines every byte. Necessary integer plus
    // fractional places cannot exceed the number of digits, which cannot
    // exceed this sign-stripped byte length. Small inputs need no zero
    // accounting; long inputs retain the existing single-pass value policy.
    if data.len() <= 65 {
        decimal_text::<false>(data)
    } else {
        decimal_text::<true>(data)
    }
}

fn decimal_text<const CHECK_PRECISION: bool>(data: &[u8]) -> Result<(), ContentError> {
    let mut point = false;
    let mut digits = 0usize;
    let mut integer_places = 0usize;
    let mut fraction = 0usize;
    let mut necessary_fraction = 0usize;
    for byte in data {
        if *byte == b'.' && !point && digits != 0 {
            point = true;
        } else if byte.is_ascii_digit() {
            digits += 1;
            if CHECK_PRECISION {
                if point {
                    fraction += 1;
                    if *byte != b'0' {
                        necessary_fraction = fraction;
                    }
                } else if integer_places != 0 || *byte != b'0' {
                    integer_places += 1;
                }
            }
        } else {
            return Err(ContentError("invalid MySQL Decimal text"));
        }
    }
    // The shared grammar permits at most one point, with a digit before it.
    // A point without following digits is therefore exactly a final dot.
    // Keep this before precision rejection, including oversized "99...9.".
    if digits == 0 || data.last() == Some(&b'.') {
        return Err(ContentError("incomplete MySQL Decimal text"));
    }
    // Leading integer zeroes and trailing fractional zeroes carry formatting
    // or scale, not additional necessary precision. Keep the original text for
    // the output boundary; only its exact-value domain is validated here.
    if CHECK_PRECISION && integer_places.saturating_add(necessary_fraction) > 65 {
        return Err(ContentError(
            "MySQL Decimal exceeds 65 necessary decimal places",
        ));
    }
    Ok(())
}

// Bound the significant digits before accumulation. A 38-digit magnitude fits
// in signed 128 bits and a 76-digit magnitude fits in signed 256 bits.
fn scaled_digits(
    data: &[u8],
    precision: u8,
    scale: u8,
    limit: u8,
) -> Result<impl Iterator<Item = u8>, ContentError> {
    let data = match data {
        [b'+' | b'-', rest @ ..] => rest,
        _ => data,
    };
    decimal_text::<false>(data)?;
    if precision == 0 || precision > limit || scale > precision {
        return Err(ContentError("invalid fixed-point Decimal schema"));
    }
    let integer_len = data.iter().position(|&b| b == b'.').unwrap_or(data.len());
    let fraction = data.len().saturating_sub(integer_len + 1);
    let padding = usize::from(scale)
        .checked_sub(fraction)
        .ok_or(ContentError("Decimal exceeds declared scale"))?;
    let integer = &data[..integer_len];
    let leading = integer.iter().take_while(|&&b| b == b'0').count();
    if integer_len - leading > usize::from(precision - scale) {
        return Err(ContentError("Decimal exceeds declared precision"));
    }
    Ok(data[leading..]
        .iter()
        .copied()
        .filter(|&b| b != b'.')
        .map(|b| b - b'0')
        .chain(std::iter::repeat_n(0, padding)))
}

/// Parse a fixed-point coefficient with up to 38 digits without rounding.
///
/// # Errors
/// Rejects malformed text, excess fractional digits or precision overflow.
pub fn decimal_i128(data: &[u8], precision: u8, scale: u8) -> Result<i128, ContentError> {
    let value =
        scaled_digits(data, precision, scale, 38)?.fold(0_i128, |n, d| n * 10 + i128::from(d));
    Ok(if data.first() == Some(&b'-') {
        -value
    } else {
        value
    })
}

/// Parse up to 76 digits as a little-endian two's-complement coefficient.
///
/// # Errors
/// Rejects malformed text, excess fractional digits or precision overflow.
pub fn decimal_i256_le(data: &[u8], precision: u8, scale: u8) -> Result<[u8; 32], ContentError> {
    let mut limbs = [0_u64; 4];
    for digit in scaled_digits(data, precision, scale, 76)? {
        let mut carry = u128::from(digit);
        for limb in &mut limbs {
            let product = u128::from(*limb) * 10 + carry;
            *limb = product as u64;
            carry = product >> 64;
        }
    }
    if data.first() == Some(&b'-') {
        let mut carry = true;
        for limb in &mut limbs {
            (*limb, carry) = (!*limb).overflowing_add(u64::from(carry));
        }
    }
    let mut bytes = [0; 32];
    for (target, limb) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(limbs) {
        target.copy_from_slice(&limb.to_le_bytes());
    }
    Ok(bytes)
}

/// Read BIT bytes directly as their declared unsigned big-endian value.
///
/// # Errors
/// Rejects invalid bit width, field length and nonzero unused high bits.
pub fn bit(data: &[u8], width: u32) -> Result<u64, ContentError> {
    if !(1..=64).contains(&width) || data.len() != width.div_ceil(8) as usize {
        return Err(ContentError(
            "BIT field length disagrees with its declared width",
        ));
    }
    let mut value = 0_u64;
    for byte in data {
        value = (value << 8) | u64::from(*byte);
    }
    if width < 64 && value >> width != 0 {
        return Err(ContentError(
            "BIT field has nonzero bits outside its declared width",
        ));
    }
    Ok(value)
}

fn digits(data: &[u8]) -> Option<u32> {
    if data.is_empty() {
        return None;
    }
    let mut value = 0_u32;
    for byte in data {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u32::from(byte - b'0'))?;
    }
    Some(value)
}

/// Gregorian date representable by Python date, without floating timestamps.
///
/// # Errors
/// Rejects zero/incomplete dates, invalid calendars and malformed text.
pub fn date(data: &[u8]) -> Result<Date, ContentError> {
    let error = ContentError("DATE value is not a representable Gregorian date");
    if data.len() != 10 || data[4] != b'-' || data[7] != b'-' {
        return Err(error);
    }
    let year = digits(&data[..4]).ok_or(error)? as i32;
    let month = digits(&data[5..7]).ok_or(error)? as u8;
    let day = digits(&data[8..]).ok_or(error)? as u8;
    date_components(year, month, day)
}

/// Validate actual native calendar components using the text decoder's policy.
///
/// # Errors
/// Rejects incomplete calendars or years outside Python's supported range.
pub fn date_components(year: i32, month: u8, day: u8) -> Result<Date, ContentError> {
    let error = ContentError("DATE value is not a representable Gregorian date");
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day == 0
        || day > month_days(i128::from(year), month)
    {
        return Err(error);
    }
    Ok(Date { year, month, day })
}

fn fraction(data: &[u8]) -> Option<u32> {
    if data.is_empty() {
        return Some(0);
    }
    if data.first() != Some(&b'.') || !(2..=7).contains(&data.len()) {
        return None;
    }
    Some(digits(&data[1..])? * 10_u32.pow(7 - data.len() as u32))
}

fn minute_second(data: &[u8]) -> Option<(u8, u8)> {
    let [m0, m1, b':', s0, s1] = *data else {
        return None;
    };
    Some((digits(&[m0, m1])? as u8, digits(&[s0, s1])? as u8))
}

/// Naive DATETIME/TIMESTAMP components exactly as the server sent them.
///
/// # Errors
/// Rejects noncalendar data and fractional seconds outside zero to six digits.
pub fn datetime(data: &[u8]) -> Result<(Date, Clock), ContentError> {
    let error = ContentError("DATETIME/TIMESTAMP value is not a representable date and clock");
    if data.len() < 19 || data[10] != b' ' || data[13] != b':' || data[16] != b':' {
        return Err(error);
    }
    let date = date(&data[..10])?;
    let hour = digits(&data[11..13]).ok_or(error)? as u8;
    let (minute, second) = minute_second(&data[14..19]).ok_or(error)?;
    let microsecond = fraction(&data[19..]).ok_or(error)?;
    Ok((date, clock_components(hour, minute, second, microsecond)?))
}

/// Validate native DATETIME components without a temporary formatted string.
///
/// # Errors
/// Uses exactly the shared calendar, clock and microsecond content rules.
pub fn datetime_components(
    year: i32,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    microsecond: u32,
) -> Result<(Date, Clock), ContentError> {
    Ok((
        date_components(year, month, day)?,
        clock_components(hour, minute, second, microsecond)?,
    ))
}

fn clock_components(
    hour: u8,
    minute: u8,
    second: u8,
    microsecond: u32,
) -> Result<Clock, ContentError> {
    if hour > 23 || minute > 59 || second > 59 || microsecond > 999_999 {
        return Err(ContentError(
            "DATETIME/TIMESTAMP value is not a representable date and clock",
        ));
    }
    Ok(Clock {
        hour,
        minute,
        second,
        microsecond,
    })
}

const MAX_TIME_HOURS: u32 = 838;
const MAX_TIME_MICROSECONDS: i128 = (MAX_TIME_HOURS as i128 + 1) * 3_600_000_000 - 1;

/// Exact signed TIME microseconds, including negative and cross-day durations.
///
/// # Errors
/// Rejects malformed text, excess fractional digits and MySQL TIME overflow.
pub fn time(data: &[u8]) -> Result<i64, ContentError> {
    let error = ContentError("invalid or out-of-range MySQL TIME value");
    let (negative, data) = if data.first() == Some(&b'-') {
        (true, &data[1..])
    } else {
        (false, data)
    };
    let colon = data.iter().position(|byte| *byte == b':').ok_or(error)?;
    if !(2..=3).contains(&colon) || data.len() < colon + 6 {
        return Err(error);
    }
    let hours = digits(&data[..colon]).ok_or(error)?;
    let (minute, second) = minute_second(&data[colon + 1..colon + 6]).ok_or(error)?;
    let micro = fraction(&data[colon + 6..]).ok_or(error)?;
    if hours > MAX_TIME_HOURS || minute > 59 || second > 59 {
        return Err(error);
    }
    let seconds = (hours * 60 + u32::from(minute)) * 60 + u32::from(second);
    let value = i64::from(seconds) * 1_000_000 + i64::from(micro);
    Ok(if negative { -value } else { value })
}

/// Validate the full signed MySQL TIME domain before narrowing.
///
/// # Errors
/// Rejects durations beyond 838:59:59.999999 in either direction.
pub fn time_duration_microseconds(microseconds: i128) -> Result<i64, ContentError> {
    (-MAX_TIME_MICROSECONDS..=MAX_TIME_MICROSECONDS)
        .contains(&microseconds)
        .then_some(microseconds as i64)
        .ok_or(ContentError("invalid or out-of-range MySQL TIME value"))
}

/// Convert TIME into a nonnegative time of day.
///
/// # Errors
/// Rejects negative and cross-day values.
pub fn time_clock_microseconds(microseconds: i64) -> Result<u64, ContentError> {
    (0..86_400_000_000)
        .contains(&microseconds)
        .then_some(microseconds as u64)
        .ok_or(ContentError(
            "TIME cannot be represented as a nonnegative clock time",
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_fields_are_opt_in_and_float_widths_are_distinct() {
        let kind = |code, options| Plan::new(code, 0, 63, 0, options).kind;
        let defaults = Options::default();
        assert!(matches!(kind(4, defaults), Kind::Float32));
        assert!(matches!(kind(5, defaults), Kind::Float64));
        assert!(matches!(kind(242, defaults), Kind::Bytes));
        assert!(matches!(kind(255, defaults), Kind::Bytes));
        let geometry = Options {
            decode_geometry: true,
            ..defaults
        };
        let vector = Options {
            decode_vector: true,
            ..defaults
        };
        assert!(matches!(kind(255, geometry), Kind::Geometry));
        assert!(matches!(kind(242, geometry), Kind::Bytes));
        assert!(matches!(kind(242, vector), Kind::Vector));
        assert!(matches!(kind(255, vector), Kind::Bytes));
    }

    #[test]
    fn fixed_coefficients_are_scaled_without_rounding() {
        use num_bigint::BigInt;
        assert_eq!(decimal_i128(b"-00012.3", 5, 3).unwrap(), -12300);
        assert_eq!(decimal_i128(b"+0.001", 3, 3).unwrap(), 1);
        assert_eq!(decimal_i128(b"-0.0", 1, 1).unwrap(), 0);
        assert_eq!(decimal_i256_le(b"-0", 76, 76).unwrap(), [0; 32]);
        assert_eq!(decimal_i256_le(b"-1", 76, 0).unwrap(), [255; 32]);
        assert_eq!(
            BigInt::from_signed_bytes_le(&decimal_i256_le(b"-12.34", 76, 4).unwrap()),
            BigInt::from(-123400)
        );
        for sign in ["", "-"] {
            for n in [1, 38, 39, 65, 66, 76] {
                let input = format!("{sign}{}", "9".repeat(n));
                let actual = decimal_i256_le(input.as_bytes(), n as u8, 0).unwrap();
                assert_eq!(BigInt::from_signed_bytes_le(&actual).to_string(), input);
                if n <= 38 {
                    assert_eq!(
                        decimal_i128(input.as_bytes(), n as u8, 0)
                            .unwrap()
                            .to_string(),
                        input
                    );
                }
            }
        }
        assert!(decimal_i256_le(&[b'9'; 77], 76, 0).is_err());
        assert!(decimal_i256_le(b"0", 77, 0).is_err());
        assert!(decimal_i128(b"0", 39, 0).is_err());
        for bad in [
            b"".as_slice(),
            b"+",
            b".1",
            b"1.",
            b"1.2.",
            b"1e2",
            b"1.00",
            b"100",
            b" 1",
            b"--1",
            &[255],
        ] {
            assert!(decimal_i128(bad, 3, 1).is_err());
            assert!(decimal_i256_le(bad, 3, 1).is_err());
        }
        for (p, s) in [(0, 0), (2, 3)] {
            assert!(decimal_i128(b"1", p, s).is_err());
            assert!(decimal_i256_le(b"1", p, s).is_err());
        }
    }

    #[test]
    fn native_domains_and_text_rounding() {
        assert_eq!(float32(b"0.1").unwrap(), 0.1_f32);
        assert_eq!(float32(b"-0.0").unwrap().to_bits(), (-0.0_f32).to_bits());
        // Slightly above the halfway point; binary64 would lose the final digit.
        let above = b"1.0000000596046447753906250001";
        assert_eq!(float32(above).unwrap().to_bits(), 1.0_f32.to_bits() + 1);
        assert_eq!(float(above).unwrap() as f32, 1.0);
        for bad in [b"NaN".as_slice(), b"Inf", b"-Inf", b"1e39"] {
            assert!(float32(bad).is_err());
        }
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(finite_f64(bad).is_err());
        }
        for n in [0, 1901, 2155] {
            assert_eq!(year(n.to_string().as_bytes()).unwrap(), n);
            assert_eq!(year_value(Integer::Signed(i64::from(n))).unwrap(), n);
        }
        for n in [-1, 1, 1900, 2156, 65536] {
            assert!(year(n.to_string().as_bytes()).is_err());
            assert!(year_value(Integer::Signed(n)).is_err());
        }
        for bits in [8, 16, 24, 32, 64] {
            let max = i64::MAX >> (64 - bits);
            let unsigned = u64::MAX >> (64 - bits);
            for n in [max, !max] {
                assert_eq!(
                    binary_integer(Integer::Signed(n), false, bits).unwrap(),
                    Integer::Signed(n)
                );
            }
            assert!(binary_integer(Integer::Unsigned(unsigned), true, bits).is_ok());
            if bits < 64 {
                assert!(binary_integer(Integer::Signed(max + 1), false, bits).is_err());
                assert!(binary_integer(Integer::Signed(!max - 1), false, bits).is_err());
                assert!(binary_integer(Integer::Unsigned(unsigned + 1), true, bits).is_err());
            }
        }
        assert!(binary_integer(Integer::Signed(0), true, 8).is_err());
        assert!(binary_integer(Integer::Unsigned(0), false, 8).is_err());
        assert!(binary_integer(Integer::Signed(0), false, 23).is_err());
    }

    #[test]
    fn clock_and_duration_limits_are_independent() {
        for n in [0, 86_399_999_999] {
            assert_eq!(time_clock_microseconds(n).unwrap(), n as u64);
        }
        for n in [-1, 86_400_000_000] {
            assert!(time_clock_microseconds(n).is_err());
        }
        for sign in [-1, 1] {
            let end = sign * 3_020_399_999_999;
            assert_eq!(time_duration_microseconds(end).unwrap(), end as i64);
            assert!(time_duration_microseconds(end + sign).is_err());
        }
        assert!(time_duration_microseconds(i128::MIN).is_err());
    }

    #[test]
    fn direct_output_routes_match_catalog_and_preserve_protocol_overrides() {
        let options = Options::default();
        for id in [11, 65, 45, 46, 255] {
            assert_eq!(
                Plan::new(253, 0, id, 10, options).text.name(),
                OutputCodec::for_collation(id).name()
            );
        }
        for type_code in [0, 7, 10, 12, 246] {
            assert!(matches!(
                Plan::new(type_code, 0, u16::MAX, 10, options).text,
                OutputCodec::Ascii(_)
            ));
        }
        assert!(matches!(
            Plan::new(245, 0, 63, 10, options).text,
            OutputCodec::Utf8(_)
        ));
        assert!(matches!(
            Plan::new(253, 0, 33, 10, options).text,
            OutputCodec::Utf8mb3
        ));
        assert!(matches!(
            Plan::new(253, 0, u16::MAX, 10, options).text,
            OutputCodec::Unknown(u16::MAX)
        ));
    }

    #[test]
    fn exact_integer_widths_and_received_float_precision_are_preserved() {
        assert_eq!(
            integer(b"-9223372036854775808", false, 64).unwrap(),
            Integer::Signed(i64::MIN)
        );
        assert_eq!(
            integer(b"18446744073709551615", true, 64).unwrap(),
            Integer::Unsigned(u64::MAX)
        );
        assert!(integer(b"128", false, 8).is_err());
        assert!(integer(b"-1", true, 64).is_err());
        assert!(integer(b"18446744073709551616", true, 64).is_err());
        assert_eq!(float(b"0.1").unwrap(), 0.1_f64);
        assert!(float(b"-1e-400").unwrap().is_sign_negative());
        assert!(float(b"1e400").is_err());
        assert!(float(b"NaN").is_err());
        assert!(decimal(b"-0.0000").is_ok());
        assert!(decimal(b"1.2300").is_ok());
        assert!(decimal(format!("0.{}1", "0".repeat(64)).as_bytes()).is_ok());
        assert!(decimal(format!("000{}.000", "9".repeat(65)).as_bytes()).is_ok());
        assert!(decimal(format!("-0.{}", "0".repeat(100)).as_bytes()).is_ok());
        assert!(decimal(format!("0.{}1", "0".repeat(65)).as_bytes()).is_err());
        assert!(decimal(b"1e4").is_err());
    }
    #[test]
    fn calendar_fractional_seconds_and_full_time_duration_are_integer_exact() {
        assert!(date(b"2024-02-29").is_ok());
        assert!(date(b"1900-02-29").is_err());
        assert!(date(b"0000-00-00").is_err());
        assert_eq!(
            datetime(b"2026-10-23 12:34:56.1").unwrap().1.microsecond,
            100000
        );
        assert_eq!(
            datetime(b"2026-10-23 12:34:56.000001")
                .unwrap()
                .1
                .microsecond,
            1
        );
        assert!(datetime(b"2026-10-23 12:34:56.1234567").is_err());
        assert_eq!(time(b"-25:00:00").unwrap(), -90_000_000_000);
        assert_eq!(time(b"-00:00:00.000001").unwrap(), -1);
        assert!(time(b"839:00:00").is_err());
        assert_eq!(bit(&[0xff; 8], 64).unwrap(), u64::MAX);
        assert!(bit(&[2], 1).is_err());
    }
}
