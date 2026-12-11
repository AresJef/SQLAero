//! MySQL length-encoded integers and nullable text lengths.

use crate::protocol::framing::WireError;
use mysql_common::io::ParseBuf;

pub(crate) const WIDE_LEN: usize = 9;

/// Return the canonical encoded width, including the marker.
#[inline]
pub(crate) const fn encoded_len(value: u64) -> usize {
    match value {
        0..=250 => 1,
        251..=65_535 => 3,
        65_536..=16_777_215 => 4,
        _ => WIDE_LEN,
    }
}

/// Fill a reserved header of canonical width, or of fixed wide width for
/// a value whose encoded length becomes known only after streaming its bytes.
#[inline]
pub(crate) fn write_into(value: u64, output: &mut [u8]) -> Result<(), WireError> {
    let width = output.len();
    if width != WIDE_LEN && width != encoded_len(value) {
        return Err(WireError::Malformed("invalid length-encoded integer width"));
    }
    if width == 1 {
        output[0] = value as u8;
    } else {
        output[0] = match width {
            3 => 0xfc,
            4 => 0xfd,
            _ => 0xfe,
        };
        output[1..].copy_from_slice(&value.to_le_bytes()[..width - 1]);
    }
    Ok(())
}

pub(crate) enum Error {
    Missing,
    Reserved,
    Truncated,
}

/// Read a length-encoded integer or the text protocol's NULL marker.
/// mysql_common supplies the integer widths and little-endian decoding.
#[inline]
pub(crate) fn read(data: &[u8], position: &mut usize) -> Result<Option<u64>, Error> {
    let remaining = data.get(*position..).ok_or(Error::Missing)?;
    match remaining.first() {
        None => Err(Error::Missing),
        Some(0xfb) => {
            *position += 1;
            Ok(None)
        }
        Some(0xff) => Err(Error::Reserved),
        Some(_) => {
            let mut input = ParseBuf(remaining);
            let value = input.checked_eat_lenenc_int().ok_or(Error::Truncated)?;
            *position = data.len() - input.len();
            Ok(Some(value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_integer_widths_and_rejects_invalid_prefixes() {
        for (value, expected) in (0..=250).map(|value| (value, vec![value as u8])).chain([
            (251, vec![0xfc, 251, 0]),
            (65_535, vec![0xfc, 255, 255]),
            (65_536, vec![0xfd, 0, 0, 1]),
            (16_777_215, vec![0xfd, 255, 255, 255]),
            (16_777_216, vec![0xfe, 0, 0, 0, 1, 0, 0, 0, 0]),
            (u64::MAX, vec![0xfe, 255, 255, 255, 255, 255, 255, 255, 255]),
        ]) {
            let width = encoded_len(value);
            let mut encoded = vec![0; 1 + width];
            write_into(value, &mut encoded[1..]).unwrap();
            assert_eq!(&encoded[1..], expected);
            let mut position = 1;
            assert_eq!(read(&encoded, &mut position).ok(), Some(Some(value)));
            assert_eq!(position, encoded.len());
            for end in 2..encoded.len() {
                let mut position = 1;
                assert!(matches!(
                    read(&encoded[..end], &mut position),
                    Err(Error::Truncated)
                ));
                assert_eq!(position, 1);
            }
        }
        let mut position = 0;
        assert_eq!(read(b"\xfb", &mut position).ok(), Some(None));
        assert_eq!(position, 1);
        assert!(matches!(
            read(b"\0\xff", &mut position),
            Err(Error::Reserved)
        ));
        assert_eq!(position, 1);
        assert!(matches!(read(b"", &mut position), Err(Error::Missing)));
        assert_eq!(position, 1);
    }

    #[test]
    fn fixed_wide_headers_round_trip_short_values_without_requiring_canonical_width() {
        let mut output = [0; WIDE_LEN];
        write_into(250, &mut output).unwrap();
        assert_eq!(output, [0xfe, 250, 0, 0, 0, 0, 0, 0, 0]);
        let mut position = 0;
        assert_eq!(read(&output, &mut position).ok(), Some(Some(250)));
        assert_eq!(position, WIDE_LEN);
        let mut too_short = [0; 1];
        assert!(write_into(251, &mut too_short).is_err());
        assert_eq!(too_short, [0]);
    }
}
