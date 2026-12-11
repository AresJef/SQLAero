//! JSON spellings for original temporal facts. This target never normalizes UTC.

use super::Error;
use sqlaero_transcode::number::{Integer, IntegerBuffer};
use sqlaero_transcode::stack::{StackBuf, StackError};
use sqlaero_transcode::temporal::{
    Clock, Date, TimeUnit, Value, split_unsigned, wide_clock, wide_date,
};
use std::num::NonZeroU32;

pub(super) fn source_error(error: sqlaero_transcode::temporal::Error) -> Error {
    match error {
        sqlaero_transcode::temporal::Error::Range(message) => Error::Range(message),
    }
}

/// Formats fixed-width temporal facts into one checked stack buffer.
pub(super) struct Formatter(StackBuf<128>);

fn formatting_error(error: StackError) -> Error {
    match error {
        StackError::Capacity(_) => Error::State("temporal text exceeds its native width"),
        _ => Error::State("temporal text was not ASCII"),
    }
}

impl Formatter {
    fn new() -> Self {
        Self(StackBuf::new())
    }

    fn put(&mut self, text: &[u8]) -> Result<(), Error> {
        self.0.push_bytes(text).map_err(formatting_error)
    }

    fn number(&mut self, value: impl Integer, width: usize) -> Result<(), Error> {
        self.0
            .push_padded_uint(value, width)
            .map_err(formatting_error)
    }

    fn unsigned(&mut self, value: u128) -> Result<(), Error> {
        let mut buffer = IntegerBuffer::new();
        let text = match u64::try_from(value) {
            Ok(value) => buffer.format(value),
            Err(_) => buffer.format(value),
        };
        self.0
            .push_str(text)
            .map_err(|error| formatting_error(error.into()))
    }

    fn date(&mut self, date: Date) -> Result<(), Error> {
        self.wide_date(i128::from(date.year), date.month, date.day)
    }

    fn wide_date(&mut self, year: i128, month: u8, day: u8) -> Result<(), Error> {
        wide_date(&mut self.0, year, month, day).map_err(formatting_error)
    }

    fn clock(&mut self, clock: Clock) -> Result<(), Error> {
        wide_clock(
            &mut self.0,
            u128::from(clock.hour),
            clock.minute,
            clock.second,
            clock.microsecond,
        )
        .map_err(formatting_error)
    }

    fn offset(&mut self, offset: Option<i128>) -> Result<(), Error> {
        let Some(offset) = offset else {
            return Ok(());
        };
        let absolute = offset.unsigned_abs();
        if absolute >= 86_400_000_000 {
            return Err(Error::State("source UTC offset is outside one day"));
        }
        self.put(if offset < 0 { b"-" } else { b"+" })?;
        self.number(absolute / 3_600_000_000, 2)?;
        self.put(b":")?;
        self.number(absolute / 60_000_000 % 60, 2)?;
        let seconds = absolute / 1_000_000 % 60;
        let micros = absolute % 1_000_000;
        if seconds != 0 || micros != 0 {
            self.put(b":")?;
            self.number(seconds, 2)?;
            if micros != 0 {
                self.put(b".")?;
                self.number(micros, 6)?;
            }
        }
        Ok(())
    }

    pub(super) fn calendar(
        date: Date,
        clock: Option<Clock>,
        offset: Option<i128>,
    ) -> Result<Self, Error> {
        let mut text = Self::new();
        text.date(date)?;
        if let Some(clock) = clock {
            text.put(b"T")?;
            text.clock(clock)?;
            text.offset(offset)?;
        }
        Ok(text)
    }

    pub(super) fn time(clock: Clock, offset: Option<i128>) -> Result<Self, Error> {
        let mut text = Self::new();
        text.clock(clock)?;
        text.offset(offset)?;
        Ok(text)
    }

    pub(super) fn duration(micros: i128) -> Result<Self, Error> {
        let (second, fraction) = split_unsigned(
            micros.unsigned_abs(),
            const { NonZeroU32::new(1_000_000).unwrap() },
        );
        let mut text = Self::new();
        text.duration_parts(micros < 0, second, fraction * 1000)?;
        Ok(text)
    }

    fn duration_parts(
        &mut self,
        negative: bool,
        second: u128,
        nanosecond: u32,
    ) -> Result<(), Error> {
        if negative {
            self.put(b"-")?;
        }
        self.put(b"P")?;
        let (days, seconds) = split_unsigned(second, const { NonZeroU32::new(86_400).unwrap() });
        if days != 0 || (second == 0 && nanosecond == 0) {
            self.unsigned(days)?;
            self.put(b"D")?;
        }
        if seconds != 0 || nanosecond != 0 {
            self.put(b"T")?;
            self.unsigned(u128::from(seconds))?;
            self.fraction(nanosecond, true)?;
            self.put(b"S")?;
        }
        Ok(())
    }

    pub(super) fn utc_ticks(
        ticks: i64,
        unit: TimeUnit,
        multiplier: u64,
        offset: i128,
    ) -> Result<Self, Error> {
        let value = sqlaero_transcode::temporal::decompose_utc(ticks, unit, multiplier, offset)
            .map_err(source_error)?;
        let mut text = Self::native(value)?;
        text.offset(Some(offset))?;
        Ok(text)
    }

    fn fraction(&mut self, nanosecond: u32, trim: bool) -> Result<(), Error> {
        if nanosecond >= 1_000_000_000 {
            return Err(Error::Range("fraction must be smaller than one second"));
        }
        if nanosecond == 0 {
            return Ok(());
        }
        let (mut digits, mut width) = if nanosecond.is_multiple_of(1000) {
            (nanosecond / 1000, 6)
        } else {
            (nanosecond, 9)
        };
        if trim {
            while digits.is_multiple_of(10) {
                digits /= 10;
                width -= 1;
            }
        }
        self.put(b".")?;
        self.number(digits, width)
    }

    fn clock_seconds(
        &mut self,
        negative: bool,
        second: u128,
        nanosecond: u32,
    ) -> Result<(), Error> {
        if negative {
            self.put(b"-")?;
        }
        if nanosecond >= 1_000_000_000 {
            return Err(Error::Range("fraction must be smaller than one second"));
        }
        let whole_microseconds = nanosecond.is_multiple_of(1000);
        wide_clock(
            &mut self.0,
            second / 3600,
            (second / 60 % 60) as u8,
            (second % 60) as u8,
            if whole_microseconds {
                nanosecond / 1000
            } else {
                0
            },
        )
        .map_err(formatting_error)?;
        if whole_microseconds {
            Ok(())
        } else {
            self.fraction(nanosecond, false)
        }
    }

    pub(super) fn native(value: Value) -> Result<Self, Error> {
        let mut text = Self::new();
        match value {
            Value::Date { year, month, day } => text.wide_date(year, month, day)?,
            Value::Datetime {
                year,
                month,
                day,
                second,
                nanosecond,
            } => {
                text.wide_date(year, month, day)?;
                text.put(b"T")?;
                text.clock_seconds(false, u128::from(second), nanosecond)?;
            }
            Value::Clock {
                negative,
                second,
                nanosecond,
            } => text.clock_seconds(negative, second, nanosecond)?,
            Value::Period {
                negative,
                count,
                unit,
            } => {
                if negative {
                    text.put(b"-")?;
                }
                text.put(b"P")?;
                text.number(count, 0)?;
                text.put(match unit {
                    TimeUnit::Year => b"Y",
                    TimeUnit::Month => b"M",
                    _ => return Err(Error::Range("calendar period unit must be year or month")),
                })?;
            }
            Value::Duration {
                negative,
                second,
                nanosecond,
            } => {
                text.duration_parts(negative, second, nanosecond)?;
            }
        }
        Ok(text)
    }

    pub(super) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporal_minimum_width_keeps_values_wider_than_two_digits() {
        for value in [0_u8, 9, 10, 59, 99, 100, 255] {
            let text = Formatter::calendar(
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
                None,
            )
            .unwrap();
            let expected = format!("2024-01-01T{value:02}:{value:02}:{value:02}.000001");
            assert_eq!(text.as_str(), expected);
        }
    }
}
