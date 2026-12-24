//! Compare product conversion with complete separately recorded SQL observations.

use sqlaero_core::charset::{codec::Codec, resolve};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

const MULTIBYTE: [&str; 9] = [
    "big5", "cp932", "ujis", "sjis", "euckr", "gb18030", "eucjpms", "gb2312", "gbk",
];
const SINGLE_BYTE: [&str; 24] = [
    "armscii8", "cp1250", "cp1251", "cp1256", "cp1257", "cp850", "cp852", "cp866", "dec8",
    "geostd8", "greek", "hebrew", "hp8", "keybcs2", "koi8r", "koi8u", "latin1", "latin2", "latin5",
    "latin7", "macce", "macroman", "swe7", "tis620",
];

fn complete_routes(routes: &HashMap<String, usize>) -> bool {
    routes.len() == MULTIBYTE.len()
        && MULTIBYTE
            .iter()
            .all(|name| routes.get(*name).is_some_and(|count| *count > 0))
}

fn complete_positions<'a>(positions: impl Iterator<Item = (&'a str, u8)>) -> bool {
    let mut seen = HashSet::new();
    for key in positions {
        if !SINGLE_BYTE.contains(&key.0) || !seen.insert(key) {
            return false;
        }
    }
    seen.len() == SINGLE_BYTE.len() * 256
}

#[test]
fn empty_routes_and_repeated_positions_cannot_satisfy_the_matrix() {
    let empty = MULTIBYTE
        .map(|name| (name.to_owned(), 0))
        .into_iter()
        .collect();
    assert!(!complete_routes(&empty));
    assert!(!complete_positions(std::iter::repeat_n(
        ("latin1", 0),
        6144
    )));
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&text[offset..offset + 2], 16).unwrap())
        .collect()
}

#[test]
#[ignore = "requires the saved SQLAERO_TEST_CHARSETS observation directory"]
fn strict_native_routes_match_all_observed_multibyte_values_and_canonical_encodings() {
    let root = PathBuf::from(std::env::var_os("SQLAERO_TEST_CHARSETS").unwrap());
    let mut routes = HashMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let filename = entry.file_name();
        let Some(name) = filename.to_str().unwrap().strip_suffix("-observed.tsv") else {
            continue;
        };
        let codec = Codec::new(resolve(Some(name), None).unwrap().charset);
        let mut inputs = HashSet::new();
        for line in std::fs::read_to_string(entry.path()).unwrap().lines() {
            let fields: Vec<_> = line.split('\t').collect();
            let bytes = unhex(fields[0]);
            if fields[1] == "-" {
                if let Ok(text) = codec.decode(&bytes) {
                    assert_ne!(
                        text.chars().count(),
                        1,
                        "{name} {} must not decode as one valid character",
                        fields[0]
                    );
                }
            } else {
                let expected_bytes = unhex(fields[1]);
                let expected = std::str::from_utf8(&expected_bytes).unwrap();
                assert_eq!(
                    codec
                        .decode(&bytes)
                        .unwrap_or_else(|error| panic!("{name} {}: {error}", fields[0])),
                    expected,
                    "{name} {}",
                    fields[0]
                );
                if fields[2] != "-" {
                    let mut actual = Vec::new();
                    codec
                        .encode(expected, &mut actual, 16)
                        .unwrap_or_else(|error| {
                            panic!("{name} {} canonical {}: {error}", fields[0], fields[2])
                        });
                    assert_eq!(actual, unhex(fields[2]), "{name} {}", fields[0]);
                }
            }
            assert!(inputs.insert(bytes), "{name} duplicate input {}", fields[0]);
        }
        let count = inputs.len();
        assert!(routes.insert(name.to_owned(), count).is_none());
        println!("{name}: {count} observations matched the product codec");
    }
    assert!(complete_routes(&routes), "{routes:?}");
}

#[test]
#[ignore = "requires the saved SQLAERO_TEST_CHARSETS observation directory"]
fn all_single_byte_positions_match_actual_server_values_and_reverse_choices() {
    let root = PathBuf::from(std::env::var_os("SQLAERO_TEST_CHARSETS").unwrap());
    let raw = std::fs::read_to_string(root.join("single-byte-mysql84.tsv")).unwrap();
    let mut lines = raw.lines().peekable();
    let positions = raw
        .lines()
        .filter_map(|line| line.strip_prefix("M\t"))
        .map(|line| {
            let mut fields = line.split('\t');
            (
                fields.next().unwrap(),
                fields.next().unwrap().parse().unwrap(),
            )
        });
    assert!(
        complete_positions(positions),
        "expected all 6144 unique charset/byte positions"
    );
    while let Some(line) = lines.next() {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields[0], "M");
        let name = fields[1];
        let byte: u8 = fields[2].parse().unwrap();
        let mut valid = fields[3] != "NULL" && fields[4] != "NULL";
        while lines.peek().is_some_and(|line| !line.starts_with("M\t")) {
            let diagnostic = lines.next().unwrap();
            let diagnostic: Vec<_> = diagnostic.split('\t').collect();
            match diagnostic[1] {
                "1300" => valid = false,
                "1287" => (),
                _ => panic!("unexpected conversion diagnostic"),
            }
        }
        let utf8 = if fields[3] == "NULL" {
            Vec::new()
        } else {
            unhex(fields[3])
        };
        let expected = std::str::from_utf8(&utf8).unwrap();
        if expected == "\u{FFFD}" || (expected == "?" && byte != b'?') {
            valid = false;
        }
        let codec = Codec::new(resolve(Some(name), None).unwrap().charset);
        if valid {
            assert_eq!(
                codec.decode(&[byte]).unwrap(),
                expected,
                "{name}/{byte:02X}"
            );
            let mut output = Vec::new();
            codec.encode(expected, &mut output, 8).unwrap();
            assert_eq!(output, unhex(fields[4]), "{name}/{byte:02X}");
            assert_eq!(
                codec.decode(&output).unwrap(),
                expected,
                "{name}/{byte:02X} must be lossless"
            );
        } else {
            assert!(codec.decode(&[byte]).is_err(), "{name}/{byte:02X}");
        }
    }
}
