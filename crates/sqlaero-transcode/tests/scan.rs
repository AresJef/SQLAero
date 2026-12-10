//! Format-independent differential tests for the portable word scanner.

use sqlaero_transcode::scan::{TextScan, below, equal, scan};

#[test]
fn first_matching_lane_agrees_with_scalar_comparison() {
    for limit in 0..=128 {
        for byte in 0..=u8::MAX {
            for lane in 0..8 {
                let mut bytes = [0x80; 8];
                bytes[lane] = byte;
                if lane < 7 {
                    bytes[lane + 1] = limit;
                }
                let expected = bytes
                    .iter()
                    .position(|&value| value < limit)
                    .map_or(TextScan::Clean, TextScan::FirstEscape);
                assert_eq!(
                    scan(&bytes, |word| below(word, limit), |value| value < limit),
                    expected
                );
            }
        }
    }

    for target in 0..=u8::MAX {
        for byte in 0..=u8::MAX {
            for lane in 0..8 {
                let mut bytes = [target ^ 1; 8];
                bytes[lane] = byte;
                let expected = if byte == target {
                    TextScan::FirstEscape(lane)
                } else {
                    TextScan::Clean
                };
                assert_eq!(
                    scan(&bytes, |word| equal(word, target), |value| value == target),
                    expected
                );
            }
        }
    }
}

#[test]
fn empty_and_tail_windows_use_only_the_scalar_predicate() {
    let mut seen = Vec::new();
    let result = scan(
        &[4, 2, 6, 3, 7, 8, 4, 9, 2, 5, 1],
        |word| equal(word, 5),
        |byte| {
            seen.push(byte);
            byte == 5
        },
    );
    assert_eq!(result, TextScan::FirstEscape(9));
    assert_eq!(seen, [2, 5]);
    assert_eq!(
        scan(&[], |_| panic!("empty word"), |_| panic!("empty tail")),
        TextScan::Clean
    );
}
