//! Escape scans over individual bytes and complete text.

use sqlaero_core::charset::codec::scan_mysql_text;
use sqlaero_core::json::scan_json_text;
use sqlaero_transcode::scan::TextScan;

fn assert_matches_scalar(bytes: &[u8]) {
    let scalar = |special: fn(&u8) -> bool| {
        bytes
            .iter()
            .position(special)
            .map_or(TextScan::Clean, TextScan::FirstEscape)
    };
    assert_eq!(
        scan_json_text(bytes),
        scalar(|byte| *byte < 32 || [34, 92].contains(byte))
    );
    assert_eq!(
        scan_mysql_text(bytes, false),
        scalar(|byte| [0, 10, 13, 26, 34, 39, 92].contains(byte))
    );
    assert_eq!(scan_mysql_text(bytes, true), scalar(|byte| *byte == 39));
}

#[test]
fn every_byte_at_every_lane_and_tail_boundary_matches_the_scalar_scan() {
    let mut storage = [b'A'; 15 + 65];
    for offset in 0..16 {
        for length in (0..=25).chain([31, 32, 33, 63, 64, 65]) {
            let bytes = &mut storage[offset..offset + length];
            assert_matches_scalar(bytes);
            for index in 0..length {
                for byte in 0..=u8::MAX {
                    bytes[index] = byte;
                    assert_matches_scalar(bytes);
                }
                bytes[index] = b'A';
            }
        }
    }
}

#[test]
fn long_clean_sparse_and_dense_slices_keep_the_exact_first_match() {
    for length in [1000, 65_536, 262_144] {
        let mut bytes = vec![0xff; length];
        assert_matches_scalar(&bytes);
        for index in [0, length / 2, length - 1] {
            for marker in [0, 10, 13, 26, 31, 34, 39, 92] {
                bytes[index] = marker;
                assert_matches_scalar(&bytes);
            }
            bytes[index] = 0xff;
        }
        // Adjacent bytes exercise subtraction borrows between lanes.
        for (byte, value) in bytes
            .iter_mut()
            .zip([0, 1, 31, 32, 34, 35, 39, 38].into_iter().cycle())
        {
            *byte = value;
        }
        for offset in 0..16 {
            assert_matches_scalar(&bytes[offset..]);
        }
    }
}

#[test]
fn all_single_bytes_match_the_escape_sets() {
    for byte in 0..=255_u8 {
        let json = byte <= 31 || [34, 92].contains(&byte);
        let mysql = [0, 10, 13, 26, 34, 39, 92].contains(&byte);
        for (scan, escapes) in [
            (scan_json_text(&[byte]), json),
            (scan_mysql_text(&[byte], false), mysql),
            (scan_mysql_text(&[byte], true), byte == 39),
        ] {
            assert_eq!(
                scan,
                if escapes {
                    TextScan::FirstEscape(0)
                } else {
                    TextScan::Clean
                },
                "byte {byte}"
            );
        }
    }
}

#[test]
fn scans_report_the_first_escape_at_its_byte_offset() {
    type Scanner = fn(&[u8]) -> TextScan;
    let scanners: [(Scanner, &str); 3] = [
        (scan_json_text, "\""),
        (|bytes| scan_mysql_text(bytes, false), "\\"),
        (|bytes| scan_mysql_text(bytes, true), "'"),
    ];
    for (scan, escape) in scanners {
        assert_eq!(scan(b""), TextScan::Clean);
        assert_eq!(scan("水😀é".as_bytes()), TextScan::Clean);
        assert_eq!(
            scan(format!("{escape}水é{escape}").as_bytes()),
            TextScan::FirstEscape(0)
        );
        assert_eq!(
            scan(format!("水{escape}😀{escape}").as_bytes()),
            TextScan::FirstEscape(3)
        );
        assert_eq!(
            scan(format!("😀é{escape}").as_bytes()),
            TextScan::FirstEscape(6)
        );
    }
    assert_eq!(
        scan_mysql_text(b"\0\n\x1a\\\"'", true),
        TextScan::FirstEscape(5)
    );
}
