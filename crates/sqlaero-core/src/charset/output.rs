//! Prepared output encodings, including server-only Unicode metadata families.

use super::{
    ASCII, Charset, CodecRoute, UTF8MB3, UTF8MB4, by_id,
    codec::{Codec, CodecError},
};

/// A column/output route. Server-only UTF families do not become valid client
/// connection charsets merely because their returned data can be decoded.
#[derive(Debug, Clone, Copy)]
pub enum OutputCodec {
    /// Native UTF-8 with a direct final-object path at the Python boundary.
    Utf8(Codec),
    /// Native ASCII with a direct final-object path at the Python boundary.
    Ascii(Codec),
    /// MySQL byte-valued text, distinct from binary-field Python bytes.
    ByteValues(Codec),
    /// One of the verified MySQL client codec mappings.
    Mysql(Codec),
    /// MySQL's BMP-only UTF-8 repertoire.
    Utf8mb3,
    /// Big-endian UTF-16, without implicit BOM removal.
    Utf16,
    /// Little-endian UTF-16, without implicit BOM removal.
    Utf16le,
    /// Big-endian UCS-2; surrogate code units are invalid.
    Ucs2,
    /// Big-endian UTF-32 scalar values.
    Utf32,
    /// An actual unrecognized collation; decoding must not guess UTF-8.
    Unknown(u16),
}
impl OutputCodec {
    /// Resolve metadata once. This does not relax connection input selection.
    #[must_use]
    pub fn for_collation(id: u16) -> Self {
        match by_id(id).map(|(_, charset)| Self::for_charset(charset)) {
            None | Some(Self::Unknown(_)) => Self::Unknown(id),
            Some(codec) => codec,
        }
    }

    /// Prepare an output route directly from a known charset. An unsupported
    /// family uses collation ID 0 because no collation was supplied.
    #[must_use]
    pub fn for_charset(charset: &'static Charset) -> Self {
        match charset.route {
            CodecRoute::Utf8 => Self::Utf8(Codec::new(charset)),
            CodecRoute::Utf8mb3 => Self::Utf8mb3,
            CodecRoute::Ascii => Self::Ascii(Codec::new(charset)),
            CodecRoute::Binary => Self::ByteValues(Codec::new(charset)),
            CodecRoute::SingleByte(_) | CodecRoute::Multibyte(_) => {
                Self::Mysql(Codec::new(charset))
            }
            CodecRoute::Unavailable => match charset.name {
                "utf16" => Self::Utf16,
                "utf16le" => Self::Utf16le,
                "ucs2" => Self::Ucs2,
                "utf32" => Self::Utf32,
                _ => Self::Unknown(0),
            },
        }
    }

    /// Prepare the canonical utf8mb4 output route without a catalog lookup.
    #[must_use]
    pub const fn utf8() -> Self {
        Self::Utf8(Codec::new(UTF8MB4))
    }

    /// Prepare the canonical ASCII output route without a catalog lookup.
    #[must_use]
    pub const fn ascii() -> Self {
        Self::Ascii(Codec::new(ASCII))
    }

    /// Canonical MySQL name used by precise Unicode content diagnostics.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Mysql(codec)
            | Self::Utf8(codec)
            | Self::Ascii(codec)
            | Self::ByteValues(codec) => codec.name(),
            Self::Utf8mb3 => "utf8mb3",
            Self::Utf16 => "utf16",
            Self::Utf16le => "utf16le",
            Self::Ucs2 => "ucs2",
            Self::Utf32 => "utf32",
            Self::Unknown(_) => "unknown MySQL collation",
        }
    }
    /// Whether every successfully decoded byte produces exactly one scalar.
    #[must_use]
    pub fn is_single_byte(self) -> bool {
        match self {
            Self::Ascii(_) | Self::ByteValues(_) => true,
            Self::Mysql(codec) => super::by_charset_name(codec.name())
                .is_some_and(|charset| matches!(charset.route, CodecRoute::SingleByte(_))),
            _ => false,
        }
    }

    /// Read one scalar and its following byte position, without allocation.
    ///
    /// # Errors
    /// Rejects an actual invalid/incomplete sequence or unavailable encoding.
    pub fn point(self, data: &[u8], start: usize) -> Result<(char, usize), CodecError> {
        if let Self::Mysql(codec)
        | Self::Utf8(codec)
        | Self::Ascii(codec)
        | Self::ByteValues(codec) = self
        {
            return codec.decode_point(data, start);
        }
        match self {
            Self::Utf8mb3 => return Codec::new(UTF8MB3).decode_point(data, start),
            Self::Unknown(_) => return Err(CodecError::Unavailable),
            _ => (),
        }
        let fail = |width: usize| CodecError::Decode {
            start,
            end: start.saturating_add(width).min(data.len()),
        };
        if matches!(self, Self::Utf32) {
            let raw: [u8; 4] = data
                .get(start..start.saturating_add(4))
                .ok_or_else(|| fail(4))?
                .try_into()
                .map_err(|_| fail(4))?;
            return Ok((
                char::from_u32(u32::from_be_bytes(raw)).ok_or_else(|| fail(4))?,
                start + 4,
            ));
        }
        let word = |index: usize| -> Option<u16> {
            let pair: [u8; 2] = data.get(index..index.checked_add(2)?)?.try_into().ok()?;
            Some(if matches!(self, Self::Utf16le) {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            })
        };
        let first = word(start).ok_or_else(|| fail(2))?;
        let (value, width) = if (0xd800..=0xdbff).contains(&first) && !matches!(self, Self::Ucs2) {
            let second = word(start + 2)
                .filter(|value| (0xdc00..=0xdfff).contains(value))
                .ok_or_else(|| fail(2))?;
            (
                0x10000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(second) - 0xdc00),
                4,
            )
        } else {
            (u32::from(first), 2)
        };
        Ok((
            char::from_u32(value).ok_or_else(|| fail(width))?,
            start + width,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn single_byte_hint_distinguishes_mysql_routes() {
        for id in [8, 11, 63] {
            assert!(OutputCodec::for_collation(id).is_single_byte());
        }
        for id in [28, 33, 45, 54, 60, 65535] {
            assert!(!OutputCodec::for_collation(id).is_single_byte());
        }
    }

    #[test]
    fn server_unicode_is_direct_and_does_not_reopen_client_charsets() {
        assert_eq!(
            OutputCodec::Utf16
                .point(&[0xd8, 0x3d, 0xde, 0x00], 0)
                .unwrap(),
            ('😀', 4)
        );
        assert_eq!(
            OutputCodec::Utf16le.point(&[0x2d, 0x4e], 0).unwrap(),
            ('中', 2)
        );
        assert_eq!(
            OutputCodec::Utf32.point(&[0, 1, 0xf6, 0], 0).unwrap(),
            ('😀', 4)
        );
        assert!(OutputCodec::Ucs2.point(&[0xd8, 0x3d], 0).is_err());
        assert!(OutputCodec::Utf16.point(&[0xd8, 0, 0x41], 0).is_err());
        assert!(super::super::resolve(Some("utf16"), None).is_err());
    }

    #[test]
    fn utf8mb3_decode_routes_report_the_same_first_invalid_byte_interval() {
        let output = OutputCodec::for_collation(33);
        let codec = Codec::new(by_id(33).unwrap().1);
        for (bytes, start, end) in [
            ("😀".as_bytes(), 0, 1),
            ("中😀".as_bytes(), 3, 4),
            (b"\xf0\x9f".as_slice(), 0, 1),
            (b"\xf0\x9f\x98\x80\xff".as_slice(), 0, 1),
            (b"a\xe4\xb8".as_slice(), 1, 3),
            (b"\xff\xf0\x9f\x98\x80".as_slice(), 0, 1),
        ] {
            for error in [
                output.point(bytes, start).unwrap_err(),
                codec.decode_point(bytes, start).unwrap_err(),
                codec.decode(bytes).unwrap_err(),
            ] {
                assert!(matches!(error, CodecError::Decode { start: s, end: e }
                    if (s, e) == (start, end)));
            }
        }
        assert_eq!(output.point("中".as_bytes(), 0).unwrap(), ('中', 3));
        assert!(matches!(
            codec.decode("中".as_bytes()).unwrap(),
            std::borrow::Cow::Borrowed("中")
        ));
    }

    #[test]
    fn constant_output_routes_match_the_catalog() {
        const UTF8: OutputCodec = OutputCodec::utf8();
        const ASCII: OutputCodec = OutputCodec::ascii();
        let data = "A😀".as_bytes();
        for (id, constant, name) in [(255, UTF8, "utf8mb4"), (11, ASCII, "ascii")] {
            let direct = OutputCodec::for_charset(by_id(id).unwrap().1);
            let lookup = OutputCodec::for_collation(id);
            for codec in [direct, constant, lookup] {
                assert_eq!(codec.name(), name);
                assert_eq!(codec.point(data, 0).unwrap(), ('A', 1));
                if id == 255 {
                    assert!(matches!(codec, OutputCodec::Utf8(_)));
                    assert_eq!(codec.point(data, 1).unwrap(), ('😀', 5));
                } else {
                    assert!(matches!(codec, OutputCodec::Ascii(_)));
                    assert!(matches!(
                        codec.point(data, 1),
                        Err(CodecError::Decode { start: 1, end: 2 })
                    ));
                }
            }
        }
        assert!(matches!(OutputCodec::for_collation(54), OutputCodec::Utf16));
        assert!(matches!(
            OutputCodec::for_collation(u16::MAX),
            OutputCodec::Unknown(u16::MAX)
        ));
    }
}
