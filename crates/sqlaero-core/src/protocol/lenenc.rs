//! Checked nullable lengths using the same integer codec as packet parsing.

use mysql_common::io::ParseBuf;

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
    use mysql_common::io::BufMutExt;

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
            let mut encoded = vec![0];
            encoded.put_lenenc_int(value);
            assert_eq!(encoded[1..], expected);
            let mut position = 1;
            assert_eq!(read(&encoded, &mut position).ok(), Some(Some(value)));
            assert_eq!(position, encoded.len());
            for end in 2..encoded.len() {
                assert!(matches!(
                    read(&encoded[..end], &mut 1),
                    Err(Error::Truncated)
                ));
            }
        }
        let mut position = 0;
        assert_eq!(read(b"\xfb", &mut position).ok(), Some(None));
        assert_eq!(position, 1);
        assert!(matches!(read(b"\xff", &mut 0), Err(Error::Reserved)));
        assert!(matches!(read(b"", &mut 0), Err(Error::Missing)));
    }
}
