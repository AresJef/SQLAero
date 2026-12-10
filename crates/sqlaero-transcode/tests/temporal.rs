//! Fixed-width temporal text against independent formatting.

use sqlaero_transcode::temporal::{fixed_calendar, fixed_clock};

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
