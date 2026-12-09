//! Escape scans over individual bytes and complete text.

use sqlaero_transcode::scan::{TextScan, scan_json_text, scan_mysql_text};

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
