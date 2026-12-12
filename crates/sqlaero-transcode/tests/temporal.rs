//! Fixed-width temporal text against independent formatting.

use sqlaero_transcode::stack::{StackBuf, StackError};
use sqlaero_transcode::temporal::{
    Error, TimeKind, TimeUnit, Value, decompose, decompose_clock, fixed_calendar, fixed_clock,
    shift_day, wide_clock,
};

#[test]
fn fixed_calendar_preserves_all_supported_years_and_component_widths() {
    for year in 0..=9999 {
        let month = (year % 100) as u8;
        let day = 99 - month;
        let expected = format!("{year:04}-{month:02}-{day:02}");
        assert_eq!(
            fixed_calendar(year, month, day).unwrap(),
            expected.as_bytes()
        );
    }
    for (year, month, day) in [
        (i128::MIN, 1, 1),
        (-1, 1, 1),
        (10_000, 1, 1),
        (i128::MAX, 1, 1),
        (9999, 100, 1),
        (9999, 1, 100),
        (9999, u8::MAX, u8::MAX),
    ] {
        assert_eq!(fixed_calendar(year, month, day), None);
    }
}

#[test]
fn fixed_clock_preserves_the_entire_buffer_and_fraction_boundaries() {
    for micros in 0..1_000_000 {
        let hour = u128::from(micros % 100);
        let minute = (micros / 100 % 100) as u8;
        let second = (micros / 10_000) as u8;
        let expected = format!("{hour:02}:{minute:02}:{second:02}.{micros:06}");
        let mut buffer = [b'x'; 15];
        let length = fixed_clock(hour, minute, second, micros, &mut buffer);
        assert_eq!(length, Some(if micros == 0 { 8 } else { 15 }));
        assert_eq!(buffer, expected.as_bytes());
    }
    for (hour, minute, second, micros) in [
        (100, 0, 0, 0),
        (u128::MAX, 0, 0, 0),
        (0, 100, 0, 0),
        (0, 0, 100, 0),
        (0, 0, 0, 1_000_000),
        (0, 0, 0, u32::MAX),
    ] {
        let mut buffer = [b'x'; 15];
        assert_eq!(fixed_clock(hour, minute, second, micros, &mut buffer), None);
        assert_eq!(buffer, [b'x'; 15]);
    }
}

#[test]
fn shift_day_checks_leap_days_and_year_boundaries_in_both_directions() {
    for (before, after) in [
        ((1900, 2, 28), (1900, 3, 1)),
        ((2000, 2, 28), (2000, 2, 29)),
        ((2000, 2, 29), (2000, 3, 1)),
        ((0, 2, 28), (0, 2, 29)),
        ((-1, 12, 31), (0, 1, 1)),
        ((i128::MIN, 1, 1), (i128::MIN, 1, 2)),
        ((i128::MAX, 12, 30), (i128::MAX, 12, 31)),
    ] {
        assert_eq!(
            shift_day(before.0, before.1, before.2, true).unwrap(),
            after
        );
        assert_eq!(shift_day(after.0, after.1, after.2, false).unwrap(), before);
    }
    for (year, month, day, forward) in [
        (i128::MIN, 1, 1, false),
        (i128::MAX, 12, 31, true),
        (1900, 2, 29, true),
        (2000, 0, 1, false),
        (2000, 13, 1, true),
        (2000, 1, 0, true),
    ] {
        assert!(matches!(
            shift_day(year, month, day, forward),
            Err(Error::Range(_))
        ));
    }
}

#[test]
fn wide_clock_appends_fixed_and_wide_spellings_with_checked_capacity() {
    for (hours, minutes, seconds, micros, expected) in [
        (0, 2, 3, 0, "00:02:03"),
        (99, 59, 58, 1, "99:59:58.000001"),
        (100, 2, 3, 0, "100:02:03"),
        (100, 2, 3, 999_999, "100:02:03.999999"),
        (
            u128::MAX,
            1,
            2,
            3,
            "340282366920938463463374607431768211455:01:02.000003",
        ),
        (1, 100, 255, 1_000_000, "01:100:255.1000000"),
    ] {
        let mut stamp = StackBuf::<64>::new();
        stamp.push_str("prefix ").unwrap();
        wide_clock(&mut stamp, hours, minutes, seconds, micros).unwrap();
        assert_eq!(stamp.as_str(), format!("prefix {expected}"));
    }
    let mut exact = StackBuf::<9>::new();
    wide_clock(&mut exact, 100, 2, 3, 0).unwrap();
    assert_eq!(exact.as_str(), "100:02:03");
    let mut short = StackBuf::<8>::new();
    assert!(matches!(
        wide_clock(&mut short, 100, 2, 3, 0),
        Err(StackError::Capacity(_))
    ));
    assert_eq!(short.as_str(), "100");
}

#[test]
fn clock_and_duration_keep_exact_fractions_across_signed_widths() {
    for (unit, per_second, nanos_per_tick) in [
        (TimeUnit::Millisecond, 1_000, 1_000_000),
        (TimeUnit::Microsecond, 1_000_000, 1_000),
        (TimeUnit::Nanosecond, 1_000_000_000, 1),
    ] {
        for (ticks, multiplier) in [
            (0, 1),
            (1, 1),
            (-1, 1),
            (i64::MAX, 1),
            (i64::MIN, 1),
            (i64::MAX, 2),
        ] {
            let magnitude = u128::from(ticks.unsigned_abs()) * u128::from(multiplier);
            let negative = ticks < 0;
            let second = magnitude / per_second;
            let nanosecond = (magnitude % per_second) as u32 * nanos_per_tick;
            assert_eq!(
                decompose(ticks, unit, multiplier, TimeKind::Duration).unwrap(),
                Value::Duration {
                    negative,
                    second,
                    nanosecond
                }
            );
            assert_eq!(
                decompose_clock(ticks, unit, multiplier).unwrap(),
                Value::Clock {
                    negative,
                    second,
                    nanosecond
                }
            );
        }
    }
}
