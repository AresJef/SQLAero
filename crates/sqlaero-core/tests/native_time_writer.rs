//! Independent literals and atomic temporal literal capacity checks.

use sqlaero_core::bind::scalar;
use sqlaero_core::protocol::framing::WireError;
use sqlaero_transcode::temporal::{Clock, Date};

#[derive(Clone, Copy)]
enum Value {
    Date(Date, Option<Clock>),
    Time(Clock),
    Duration(i128),
}

struct Case {
    value: Value,
    expected: &'static [u8],
}

impl Case {
    fn write(&self, output: &mut Vec<u8>, limit: usize) -> Result<(), WireError> {
        match self.value {
            Value::Date(date, clock) => scalar::date_time(output, date, clock, limit),
            Value::Time(clock) => scalar::time(output, clock, limit),
            Value::Duration(micros) => scalar::duration(output, micros, limit),
        }
    }
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            value: Value::Date(
                Date {
                    year: 0,
                    month: 1,
                    day: 1,
                },
                None,
            ),
            expected: b"'0000-01-01'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: 10000,
                    month: 1,
                    day: 1,
                },
                None,
            ),
            expected: b"'10000-01-01'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: -1,
                    month: 1,
                    day: 1,
                },
                None,
            ),
            expected: b"'-0001-01-01'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: i32::MIN,
                    month: 1,
                    day: 1,
                },
                None,
            ),
            expected: b"'-2147483648-01-01'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: i32::MAX,
                    month: 1,
                    day: 1,
                },
                None,
            ),
            expected: b"'2147483647-01-01'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: 0,
                    month: 12,
                    day: 31,
                },
                Some(Clock {
                    hour: 23,
                    minute: 59,
                    second: 59,
                    microsecond: 0,
                }),
            ),
            expected: b"'0000-12-31 23:59:59'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: 10000,
                    month: 1,
                    day: 1,
                },
                Some(Clock {
                    hour: 0,
                    minute: 0,
                    second: 0,
                    microsecond: 1,
                }),
            ),
            expected: b"'10000-01-01 00:00:00.000001'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: 2024,
                    month: 2,
                    day: 29,
                },
                Some(Clock {
                    hour: 12,
                    minute: 34,
                    second: 56,
                    microsecond: 100000,
                }),
            ),
            expected: b"'2024-02-29 12:34:56.100000'",
        },
        Case {
            value: Value::Date(
                Date {
                    year: i32::MIN,
                    month: u8::MAX,
                    day: u8::MAX,
                },
                Some(Clock {
                    hour: u8::MAX,
                    minute: u8::MAX,
                    second: u8::MAX,
                    microsecond: u32::MAX,
                }),
            ),
            expected: b"'-2147483648-255-255 255:255:255.4294967295'",
        },
        Case {
            value: Value::Time(Clock {
                hour: 12,
                minute: 34,
                second: 56,
                microsecond: 1,
            }),
            expected: b"'12:34:56.000001'",
        },
        Case {
            value: Value::Time(Clock {
                hour: 23,
                minute: 59,
                second: 59,
                microsecond: 999999,
            }),
            expected: b"'23:59:59.999999'",
        },
        Case {
            value: Value::Time(Clock {
                hour: 95,
                minute: 125,
                second: 90,
                microsecond: 5_000_001,
            }),
            expected: b"'97:06:35.000001'",
        },
        Case {
            value: Value::Duration(3_599_999_999),
            expected: b"'00:59:59.999999'",
        },
        Case {
            value: Value::Duration(-3_600_000_000),
            expected: b"'-01:00:00'",
        },
        Case {
            value: Value::Duration(i128::MIN),
            expected: b"'-47261439850130342147690917698:51:24.105728'",
        },
        Case {
            value: Value::Duration(i128::MAX),
            expected: b"'47261439850130342147690917698:51:24.105727'",
        },
        Case {
            value: Value::Duration(0),
            expected: b"'00:00:00'",
        },
        Case {
            value: Value::Duration(-1),
            expected: b"'-00:00:00.000001'",
        },
        Case {
            value: Value::Duration(100000),
            expected: b"'00:00:00.100000'",
        },
        Case {
            value: Value::Duration(999999),
            expected: b"'00:00:00.999999'",
        },
        Case {
            value: Value::Duration(-999999999 * 86400000000i128 + 1),
            expected: b"'-23999999975:59:59.999999'",
        },
    ]
}

#[test]
fn temporal_literals_preserve_full_integer_domains_and_microseconds() {
    for case in cases() {
        let mut output = b"\x03SELECT ".to_vec();
        case.write(&mut output, usize::MAX).unwrap();
        assert_eq!(&output[..8], b"\x03SELECT ");
        assert_eq!(&output[8..], case.expected);
    }
}

#[test]
fn temporal_limit_error_reports_full_width_without_writing() {
    for case in cases() {
        for prefix in [&b""[..], &b"\x03SELECT "[..]] {
            let full = prefix.len() + case.expected.len();
            for limit in 0..=full + 1 {
                let mut output = prefix.to_vec();
                let result = case.write(&mut output, limit);
                if limit >= full {
                    result.unwrap();
                    assert_eq!(&output[..prefix.len()], prefix);
                    assert_eq!(&output[prefix.len()..], case.expected);
                } else {
                    assert!(matches!(result, Err(WireError::Limit {
                        required, limit: actual_limit,
                    }) if required == full && actual_limit == limit));
                    assert_eq!(output, prefix);
                }
            }
        }
    }
}
