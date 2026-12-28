//! Strict conversion and SQL quoting under one prepared MySQL charset route.

use super::{Charset, CodecRoute, multibyte, single_byte};
use crate::protocol::framing::WireError;
use sqlaero_transcode::buffer;
use sqlaero_transcode::scan::{TextScan, equal, scan, splat};
use std::borrow::Cow;

#[inline]
fn append(output: &mut Vec<u8>, bytes: &[u8], limit: usize) -> Result<(), WireError> {
    buffer::append(output, bytes, limit).map_err(Into::into)
}

#[inline]
fn reserve(output: &mut Vec<u8>, additional: usize, limit: usize) -> Result<(), WireError> {
    buffer::reserve(output, additional, limit).map_err(Into::into)
}

/// A precise content error or an actual native request-buffer failure.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    /// One Unicode scalar cannot be encoded. The offset is a UTF-8 byte index;
    /// the binding converts it to an original Python character index on error.
    #[error("character U+{point:04X} at UTF-8 byte {offset} cannot be encoded")]
    Encode {
        /// UTF-8 start offset in the original valid source.
        offset: usize,
        /// Unrepresentable Unicode scalar.
        point: u32,
    },
    /// A known charset rejects this precise input-byte interval.
    #[error("invalid encoded byte sequence at [{start},{end})")]
    Decode {
        /// First invalid byte.
        start: usize,
        /// End of the invalid/incomplete sequence.
        end: usize,
    },
    /// A route has not yet been installed or is excluded by policy.
    #[error("charset conversion route is unavailable")]
    Unavailable,
    /// A logical request or native allocation limit was encountered.
    #[error(transparent)]
    Wire(#[from] WireError),
}

/// A canonical route prepared once for a connection or column strategy.
#[derive(Debug, Clone, Copy)]
pub struct Codec {
    charset: &'static Charset,
}

impl Codec {
    /// Retain a static catalog route, without per-value imports or label parsing.
    #[must_use]
    pub const fn new(charset: &'static Charset) -> Self {
        Self { charset }
    }

    /// Whether UTF-8 source bytes are exactly the encoded character bytes.
    #[must_use]
    pub(crate) fn is_utf8(&self) -> bool {
        matches!(self.charset.route, CodecRoute::Utf8)
    }

    /// Conservative UTF-8 storage bound per encoded byte. Admission still
    /// depends on actual encoded bytes, including SQL escapes when applicable.
    #[must_use]
    pub fn max_utf8_bytes_per_encoded_byte(&self) -> usize {
        use super::Multibyte;
        match self.charset.route {
            CodecRoute::Utf8 | CodecRoute::Utf8mb3 | CodecRoute::Ascii => 1,
            CodecRoute::Binary => 2,
            CodecRoute::Multibyte(Multibyte::Sjis | Multibyte::Cp932)
            | CodecRoute::SingleByte(_) => 3,
            CodecRoute::Multibyte(_) | CodecRoute::Unavailable => 4,
        }
    }

    /// Return the canonical MySQL family used in content-error diagnostics.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.charset.name
    }

    /// Return a character width in bytes already produced by this strict codec.
    /// SQL lexical scanning uses it to keep multibyte trail punctuation inside
    /// its character. This is not a replacement for validating remote bytes.
    #[must_use]
    pub fn encoded_width(&self, input: &[u8]) -> usize {
        match self.charset.route {
            CodecRoute::Multibyte(kind) => multibyte::width(kind, input),
            CodecRoute::Utf8 | CodecRoute::Utf8mb3 => input.first().map_or(0, |byte| {
                if *byte < 128 {
                    1
                } else {
                    byte.leading_ones() as usize
                }
            }),
            _ => usize::from(!input.is_empty()),
        }
    }

    /// Test the actual MySQL whitespace/control byte class after --. This is
    /// lexical policy, prepared from fixed server observations, not a Unicode
    /// whitespace guess or an extra per-value/server check.
    #[must_use]
    pub fn comment_space(&self, byte: u8) -> bool {
        let masks: &[u64; 4] = match self.charset.route {
            CodecRoute::SingleByte(index) => &super::lexer_space::SINGLE[usize::from(index)],
            CodecRoute::Multibyte(kind) => &super::lexer_space::MULTI[kind as usize],
            CodecRoute::Utf8 | CodecRoute::Utf8mb3 => &super::lexer_space::BASIC[0],
            CodecRoute::Ascii => &super::lexer_space::BASIC[1],
            CodecRoute::Binary => &super::lexer_space::BASIC[2],
            CodecRoute::Unavailable => return false,
        };
        masks[usize::from(byte) / 64] & (1 << (byte % 64)) != 0
    }

    /// Encode SQL source text, without treating it as an SQL string literal.
    ///
    /// # Errors
    /// Returns an exact unmappable-character or request-buffer failure.
    pub fn encode(&self, text: &str, output: &mut Vec<u8>, limit: usize) -> Result<(), CodecError> {
        self.write::<0>(text, output, limit)
    }

    /// Quote one identifier without using SQL value escaping. Embedded
    /// backticks are doubled only when they are complete encoded characters.
    ///
    /// # Errors
    /// Returns precise encoding, capacity or allocation failure.
    pub fn identifier(
        &self,
        text: &str,
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<(), CodecError> {
        append(output, b"`", limit)?;
        self.identifier_fragment(text, output, limit)?;
        append(output, b"`", limit)?;
        Ok(())
    }

    /// Write a bounded fragment inside an already opened identifier. Hosts
    /// retain their normal signal/deadline checks between source fragments.
    ///
    /// # Errors
    /// Returns the same strict encoding and request failures as identifier.
    pub fn identifier_fragment(
        &self,
        text: &str,
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<(), CodecError> {
        self.write::<3>(text, output, limit)
    }

    /// Encode and quote a SQL value under the actual backslash mode. The mode
    /// is selected outside the conversion loop; multibyte trail bytes must
    /// never be mistaken for independent quote/backslash characters.
    ///
    /// # Errors
    /// Returns an exact unmappable-character or request-buffer failure. The
    /// caller discards the incomplete current request rather than sending it.
    pub fn literal(
        &self,
        text: &str,
        output: &mut Vec<u8>,
        no_backslash: bool,
        limit: usize,
    ) -> Result<(), CodecError> {
        let bytes = text.as_bytes();
        if bytes.len() <= 16 && self.is_utf8() {
            return if no_backslash {
                short_utf8_literal::<2>(bytes, output, limit)
            } else {
                short_utf8_literal::<1>(bytes, output, limit)
            }
            .map_err(Into::into);
        }
        if self.is_utf8() || self.ascii_literal_identity(text) {
            let scan = scan_literal(bytes, no_backslash);
            if matches!(scan, TextScan::Clean) {
                return append_clean_literal(bytes, output, limit).map_err(Into::into);
            }
            append(output, b"'", limit)?;
            if no_backslash {
                escaped_mysql::<2>(bytes, scan, output, limit)?;
            } else {
                escaped_mysql::<1>(bytes, scan, output, limit)?;
            }
            return append(output, b"'", limit).map_err(Into::into);
        }
        append(output, b"'", limit)?;
        self.literal_fragment(text, output, no_backslash, limit)?;
        append(output, b"'", limit)?;
        Ok(())
    }

    fn ascii_literal_identity(&self, text: &str) -> bool {
        match self.charset.route {
            CodecRoute::Ascii => text.is_ascii(),
            CodecRoute::SingleByte(index) => {
                single_byte::ASCII_IDENTITY[usize::from(index)] && text.is_ascii()
            }
            _ => false,
        }
    }

    /// Count SQL-escaped bytes without delimiters for identity UTF-8 codecs.
    /// Other encodings require conversion and return `None`.
    #[must_use]
    pub fn utf8_literal_fragment_len(&self, text: &str, no_backslash: bool) -> Option<usize> {
        if !self.is_utf8() {
            return None;
        }
        let bytes = text.as_bytes();
        let TextScan::FirstEscape(first) = scan_literal(bytes, no_backslash) else {
            return Some(bytes.len());
        };
        let tail = &bytes[first..];
        let extra = if no_backslash {
            escape_expansion::<2>(tail)
        } else {
            escape_expansion::<1>(tail)
        };
        Some(bytes.len().saturating_add(extra))
    }

    /// Write complete Unicode characters inside an already opened SQL literal.
    /// Binding uses bounded fragments to check deadlines/signals between work
    /// units; fragments never split a source scalar or an encoded character.
    ///
    /// # Errors
    /// Returns the same precise conversion or request-buffer failure as literal.
    pub fn literal_fragment(
        &self,
        text: &str,
        output: &mut Vec<u8>,
        no_backslash: bool,
        limit: usize,
    ) -> Result<(), CodecError> {
        if text.len() >= 16 && (self.is_utf8() || self.ascii_literal_identity(text)) {
            let bytes = text.as_bytes();
            let scan = scan_literal(bytes, no_backslash);
            if no_backslash {
                escaped_mysql::<2>(bytes, scan, output, limit)?;
            } else {
                escaped_mysql::<1>(bytes, scan, output, limit)?;
            }
        } else if no_backslash {
            self.write::<2>(text, output, limit)?;
        } else {
            self.write::<1>(text, output, limit)?;
        }
        Ok(())
    }

    fn write<const MODE: u8>(
        &self,
        text: &str,
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<(), CodecError> {
        if matches!(self.charset.route, CodecRoute::Utf8) {
            return escaped::<MODE>(text.as_bytes(), output, limit).map_err(Into::into);
        }
        if matches!(self.charset.route, CodecRoute::Utf8mb3) {
            return bmp_escaped::<MODE>(text, output, limit);
        }
        if let CodecRoute::Multibyte(kind) = self.charset.route {
            for (offset, point) in text.char_indices() {
                let encoded = multibyte::encode(kind, point).ok_or(CodecError::Encode {
                    offset,
                    point: u32::from(point),
                })?;
                if encoded.as_bytes().len() == 1 {
                    escaped::<MODE>(encoded.as_bytes(), output, limit)?;
                } else {
                    // A complete verified character is indivisible: a trail
                    // byte equal to 0x5C must not acquire a second backslash.
                    append(output, encoded.as_bytes(), limit)?;
                }
            }
            return Ok(());
        }
        for (offset, point) in text.char_indices() {
            let byte = match self.charset.route {
                CodecRoute::Ascii if point.is_ascii() => point as u8,
                CodecRoute::Binary if u32::from(point) <= 255 => point as u8,
                CodecRoute::SingleByte(index) => {
                    let index = usize::from(index);
                    if point.is_ascii() && single_byte::ASCII_IDENTITY[index] {
                        point as u8
                    } else {
                        let entries = single_byte::ENCODE[index];
                        let found = entries
                            .binary_search_by_key(&u32::from(point), |entry| entry.0)
                            .map_err(|_| CodecError::Encode {
                                offset,
                                point: u32::from(point),
                            })?;
                        entries[found].1
                    }
                }
                CodecRoute::Multibyte(_) | CodecRoute::Unavailable => {
                    return Err(CodecError::Unavailable);
                }
                _ => {
                    return Err(CodecError::Encode {
                        offset,
                        point: u32::from(point),
                    });
                }
            };
            escaped::<MODE>(&[byte], output, limit)?;
        }
        Ok(())
    }

    /// Decode complete known-charset bytes strictly. Valid UTF-8 is borrowed;
    /// another charset owns only the necessary native transcoding buffer.
    ///
    /// # Errors
    /// Returns a precise invalid byte range or actual native allocation failure.
    pub fn decode<'a>(&self, bytes: &'a [u8]) -> Result<Cow<'a, str>, CodecError> {
        if matches!(self.charset.route, CodecRoute::Utf8 | CodecRoute::Utf8mb3) {
            let decoded = std::str::from_utf8(bytes);
            if matches!(self.charset.route, CodecRoute::Utf8mb3) {
                // Include the invalid sequence's lead so that even a truncated
                // four-byte sequence is reported at its lead, as in decode_point.
                let end = decoded
                    .as_ref()
                    .map_or_else(|error| error.valid_up_to() + 1, |_| bytes.len());
                if let Some(start) = bytes[..end].iter().position(|&byte| byte >= 0xf0) {
                    return Err(CodecError::Decode {
                        start,
                        end: start + 1,
                    });
                }
            }
            return decoded
                .map(Cow::Borrowed)
                .map_err(|error| CodecError::Decode {
                    start: error.valid_up_to(),
                    end: error.valid_up_to()
                        + error
                            .error_len()
                            .unwrap_or(bytes.len() - error.valid_up_to()),
                });
        }
        let mut output = String::new();
        output.try_reserve(bytes.len()).map_err(WireError::from)?;
        let mut start = 0;
        while start < bytes.len() {
            let (point, end) = self.decode_point(bytes, start)?;
            output
                .try_reserve(point.len_utf8())
                .map_err(WireError::from)?;
            output.push(point);
            start = end;
        }
        Ok(Cow::Owned(output))
    }

    /// Decode exactly one native character without constructing a String.
    /// Output materialization reuses the same verified MySQL mappings while
    /// charging only the actual bounded transcoding buffer it needs.
    ///
    /// # Errors
    /// Returns the first invalid interval in the original byte slice.
    pub fn decode_point(&self, bytes: &[u8], start: usize) -> Result<(char, usize), CodecError> {
        let byte = *bytes
            .get(start)
            .ok_or(CodecError::Decode { start, end: start })?;
        if let CodecRoute::Multibyte(kind) = self.charset.route {
            let width = multibyte::width(kind, &bytes[start..]);
            let end = start.saturating_add(width).min(bytes.len());
            if end - start != width {
                return Err(CodecError::Decode { start, end });
            }
            let point = multibyte::decode(kind, &bytes[start..end])
                .ok_or(CodecError::Decode { start, end })?;
            return Ok((point, end));
        }
        if matches!(self.charset.route, CodecRoute::Utf8 | CodecRoute::Utf8mb3) {
            let width = if byte < 128 {
                1
            } else {
                byte.leading_ones() as usize
            };
            let max_width = if matches!(self.charset.route, CodecRoute::Utf8mb3) {
                3
            } else {
                4
            };
            if !(1..=max_width).contains(&width) {
                return Err(CodecError::Decode {
                    start,
                    end: start + 1,
                });
            }
            let end = start.saturating_add(width).min(bytes.len());
            let point = std::str::from_utf8(&bytes[start..end])
                .map_err(|error| CodecError::Decode {
                    start,
                    end: start + error.error_len().unwrap_or(end - start),
                })?
                .chars()
                .next()
                .ok_or(CodecError::Decode { start, end })?;
            return Ok((point, end));
        }
        let point = match self.charset.route {
            CodecRoute::Ascii if byte < 128 => Some(char::from(byte)),
            CodecRoute::Binary => Some(char::from(byte)),
            CodecRoute::SingleByte(index) => {
                char::from_u32(single_byte::DECODE[usize::from(index)][usize::from(byte)])
            }
            CodecRoute::Unavailable => {
                return Err(CodecError::Unavailable);
            }
            _ => None,
        }
        .ok_or(CodecError::Decode {
            start,
            end: start + 1,
        })?;
        Ok((point, start + 1))
    }
}

fn bmp_escaped<const MODE: u8>(
    text: &str,
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), CodecError> {
    let bytes = text.as_bytes();
    let mut start = 0;
    for (offset, byte) in bytes.iter().copied().enumerate() {
        // A four-byte UTF-8 leader is the only byte class above 0xEF in a
        // validated str. Check it in the same pass as SQL metacharacters.
        if byte >= 0xf0 {
            let point = text[offset..].chars().next().ok_or(CodecError::Decode {
                start: offset,
                end: offset,
            })?;
            return Err(CodecError::Encode {
                offset,
                point: u32::from(point),
            });
        }
        if let Some(encoded) = escape::<MODE>(byte) {
            append(output, &bytes[start..offset], limit)?;
            append(output, encoded, limit)?;
            start = offset + 1;
        }
    }
    append(output, &bytes[start..], limit).map_err(Into::into)
}

fn escape<const MODE: u8>(byte: u8) -> Option<&'static [u8]> {
    if MODE == 0 {
        return None;
    }
    if MODE == 3 {
        return if byte == b'`' { Some(b"``") } else { None };
    }
    if MODE == 2 {
        return if byte == b'\'' { Some(b"''") } else { None };
    }
    match byte {
        0 => Some(b"\\0"),
        b'\n' => Some(b"\\n"),
        b'\r' => Some(b"\\r"),
        0x1a => Some(b"\\Z"),
        b'\\' => Some(b"\\\\"),
        b'\'' => Some(b"\\'"),
        b'"' => Some(b"\\\""),
        _ => None,
    }
}

/// Assemble one bounded, complete UTF-8 literal with the common escape map.
fn short_utf8_literal<const MODE: u8>(
    bytes: &[u8],
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), WireError> {
    // Keep the two-word clean scan and direct copy at the short-path boundary.
    if bytes.len() == 16 && matches!(scan_mysql_text(bytes, MODE == 2), TextScan::Clean) {
        return append_clean_literal(bytes, output, limit);
    }
    // At most sixteen UTF-8 bytes, two output bytes per input byte plus
    // two quotes. Delimiters and escapes are ASCII, never UTF-8 trail bytes.
    let mut literal = [0; 34];
    literal[0] = b'\'';
    let mut end = 1;
    for &byte in bytes {
        if let Some(encoded) = escape::<MODE>(byte) {
            let next = end + encoded.len();
            literal[end..next].copy_from_slice(encoded);
            end = next;
        } else {
            literal[end] = byte;
            end += 1;
        }
    }
    literal[end] = b'\'';
    end += 1;
    append(output, &literal[..end], limit)
}

#[inline]
fn append_clean_literal(bytes: &[u8], output: &mut Vec<u8>, limit: usize) -> Result<(), WireError> {
    reserve(output, bytes.len() + 2, limit)?;
    output.push(b'\'');
    output.extend_from_slice(bytes);
    output.push(b'\'');
    Ok(())
}

fn escaped<const MODE: u8>(
    bytes: &[u8],
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), WireError> {
    if MODE == 0 {
        return append(output, bytes, limit);
    }
    if bytes.len() < 16 {
        return escaped_scalar::<MODE>(bytes, output, limit);
    }
    if MODE == 3 {
        let mut start = 0;
        for index in memchr::memchr_iter(b'`', bytes) {
            if start < index || output.len() > limit {
                append(output, &bytes[start..index], limit)?;
            }
            append(output, b"``", limit)?;
            start = index + 1;
        }
        if start < bytes.len() || output.len() > limit {
            append(output, &bytes[start..], limit)?;
        }
        return Ok(());
    }
    escaped_mysql::<MODE>(bytes, scan_literal(bytes, MODE == 2), output, limit)
}

/// Find the first byte that needs escaping in a MySQL string literal.
/// With backslash escapes disabled, only the single quote needs escaping.
/// This scans raw bytes. The caller must use an encoding where each matched
/// byte represents a standalone character, such as UTF-8. Do not scan Shift_JIS
/// or GBK directly because a matching byte can be a multibyte trail byte.
pub fn scan_mysql_text(bytes: &[u8], no_backslash: bool) -> TextScan {
    if no_backslash {
        scan(bytes, |word| equal(word, b'\''), |byte| byte == b'\'')
    } else {
        scan(
            bytes,
            |word| {
                // Newline and SUB differ only in bit 4.
                equal(word & !splat(0x10), b'\n')
                    | equal(word, 0)
                    | equal(word, b'\r')
                    | equal(word, b'\\')
                    | equal(word, b'\'')
                    | equal(word, b'"')
            },
            |byte| matches!(byte, 0 | b'\n' | b'\r' | 0x1A | b'\\' | b'\'' | b'"'),
        )
    }
}

fn scan_literal(bytes: &[u8], no_backslash: bool) -> TextScan {
    if bytes.len() < 64 {
        return scan_mysql_text(bytes, no_backslash);
    }
    if no_backslash {
        return memchr::memchr(b'\'', bytes).map_or(TextScan::Clean, TextScan::FirstEscape);
    }

    // A short scalar scan finds dense escaping early. Longer clean runs use
    // the native marker search and a vectorizable control-byte reduction.
    let (prefix, tail) = bytes.split_at(16);
    let scan = scan_mysql_text(prefix, false);
    if let TextScan::FirstEscape(_) = scan {
        return scan;
    }
    let marker = memchr::memchr3(b'\'', b'"', b'\\', tail);
    let clean = &tail[..marker.unwrap_or(tail.len())];
    if clean.iter().copied().min().is_none_or(|byte| byte >= 0x20) {
        return marker.map_or(TextScan::Clean, |offset| {
            TextScan::FirstEscape(prefix.len() + offset)
        });
    }

    match scan_mysql_text(tail, false) {
        TextScan::Clean => TextScan::Clean,
        TextScan::FirstEscape(offset) => TextScan::FirstEscape(prefix.len() + offset),
    }
}

fn escape_expansion<const MODE: u8>(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .filter_map(|&byte| escape::<MODE>(byte))
        .fold(0usize, |extra, replacement| {
            extra.saturating_add(replacement.len() - 1)
        })
}

fn escaped_mysql<const MODE: u8>(
    bytes: &[u8],
    scan: TextScan,
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), WireError> {
    let TextScan::FirstEscape(first) = scan else {
        return append(output, bytes, limit);
    };
    if first != 0 || output.len() > limit {
        append(output, &bytes[..first], limit)?;
    }
    let tail = &bytes[first..];
    let spare = limit.min(output.capacity()).saturating_sub(output.len());
    if tail
        .len()
        .checked_mul(2)
        .is_some_and(|size| size <= spare || (size <= 4096 && reserve(output, size, limit).is_ok()))
    {
        // Every replacement is at most two bytes. Entire clean spans and
        // replacements can now be copied without another fallible reserve.
        let mut start = 0;
        for (index, &byte) in tail.iter().enumerate() {
            if let Some(replacement) = escape::<MODE>(byte) {
                output.extend_from_slice(&tail[start..index]);
                output.extend_from_slice(replacement);
                start = index + 1;
            }
        }
        output.extend_from_slice(&tail[start..]);
        Ok(())
    } else {
        escaped_scalar::<MODE>(tail, output, limit)
    }
}

/// Preserve the original small/control-rich loop rather than probing a native
/// search again after each closely spaced delimiter.
fn escaped_scalar<const MODE: u8>(
    bytes: &[u8],
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), WireError> {
    let mut start = 0;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if let Some(encoded) = escape::<MODE>(byte) {
            if start < index || output.len() > limit {
                append(output, &bytes[start..index], limit)?;
            }
            append(output, encoded, limit)?;
            start = index + 1;
        }
    }
    if start < bytes.len() || output.len() > limit {
        append(output, &bytes[start..], limit)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charset::resolve;
    #[test]
    fn complete_utf8_literal_matches_mysql_escaping_for_every_byte_character() {
        let codec = Codec::new(resolve(None, None).unwrap().charset);
        for no_backslash in [false, true] {
            for marker in 0..=255_u8 {
                let value = format!("abcdefghijklmnop{}abcdefghijklmnop", char::from(marker));
                let escaped = match (no_backslash, marker) {
                    (true, b'\'') => "''".to_owned(),
                    (false, 0) => r"\0".to_owned(),
                    (false, b'\n') => r"\n".to_owned(),
                    (false, b'\r') => r"\r".to_owned(),
                    (false, 26) => r"\Z".to_owned(),
                    (false, b'\\') => r"\\".to_owned(),
                    (false, b'\'') => r"\'".to_owned(),
                    (false, b'"') => "\\\"".to_owned(),
                    _ => char::from(marker).to_string(),
                };
                let expected = format!("'abcdefghijklmnop{escaped}abcdefghijklmnop'").into_bytes();
                assert_eq!(
                    codec.utf8_literal_fragment_len(&value, no_backslash),
                    Some(expected.len() - 2)
                );
                let mut actual = Vec::new();
                codec
                    .literal(&value, &mut actual, no_backslash, expected.len())
                    .unwrap();
                assert_eq!(
                    actual, expected,
                    "marker={marker}, no_backslash={no_backslash}"
                );
            }
        }
    }

    #[test]
    fn fragment_lengths_preserve_utf8_boundaries_and_require_identity_encoding() {
        let codec = Codec::new(resolve(None, None).unwrap().charset);
        let legacy = Codec::new(resolve(Some("utf8mb3"), None).unwrap().charset);
        assert_eq!(legacy.utf8_literal_fragment_len("abc", false), None);
        for no_backslash in [false, true] {
            let mut output = Vec::new();
            let mut length = 0;
            for part in ["", "😀", &"中".repeat(100), &"'\\😀".repeat(256), "🦀"] {
                length += codec.utf8_literal_fragment_len(part, no_backslash).unwrap();
                codec
                    .literal_fragment(part, &mut output, no_backslash, usize::MAX)
                    .unwrap();
                assert_eq!(length, output.len());
            }
        }
    }

    #[test]
    fn clean_identity_literals_reserve_the_complete_size_before_writing() {
        for charset in ["utf8mb4", "ascii", "latin1"] {
            let codec = Codec::new(resolve(Some(charset), None).unwrap().charset);
            for len in [0, 15, 16, 17, 63, 64, 65] {
                // A tab is below 0x20 but does not require backslash escaping.
                let value = "\t".repeat(len);
                let expected = format!("prefix'{value}'");
                let required = expected.len();
                for no_backslash in [false, true] {
                    for limit in [5, required - 1] {
                        let mut actual = b"prefix".to_vec();
                        assert!(matches!(
                            codec.literal(&value, &mut actual, no_backslash, limit),
                            Err(CodecError::Wire(WireError::Limit { required: n, limit: l }))
                                if n == required && l == limit
                        ));
                        assert_eq!(actual, b"prefix");
                        codec
                            .literal(&value, &mut actual, no_backslash, required)
                            .unwrap();
                        assert_eq!(actual, expected.as_bytes());
                    }
                }
            }
        }
    }

    #[test]
    fn ascii_identity_fragments_reserve_the_exact_size_under_a_tight_limit() {
        let text = "abcdefghijklmnop";
        for charset in ["ascii", "latin1"] {
            let codec = Codec::new(resolve(Some(charset), None).unwrap().charset);
            for no_backslash in [false, true] {
                let mut output = b"prefix".to_vec();
                let required = output.len() + text.len();
                let limit = required - 1;
                assert!(matches!(
                    codec.literal_fragment(text, &mut output, no_backslash, limit),
                    Err(CodecError::Wire(WireError::Limit { required: n, limit: l }))
                        if n == required && l == limit
                ));
                assert_eq!(output, b"prefix");
                codec
                    .literal_fragment(text, &mut output, no_backslash, required)
                    .unwrap();
                assert_eq!(output, b"prefixabcdefghijklmnop");
            }
        }
    }

    #[test]
    fn short_utf8_literal_reserves_all_escapes_and_quotes_before_writing() {
        let codec = Codec::new(resolve(None, None).unwrap().charset);
        let source = "\0".repeat(16);
        let expected = format!("prefix'{}'", "\\0".repeat(16));
        let limit = expected.len();
        let mut actual = b"prefix".to_vec();
        assert!(matches!(
            codec.literal(&source, &mut actual, false, 8),
            Err(CodecError::Wire(WireError::Limit { required, .. })) if required == limit
        ));
        assert_eq!(actual, b"prefix");
        codec.literal(&source, &mut actual, false, limit).unwrap();
        assert_eq!(actual, expected.as_bytes());
    }
    #[test]
    fn native_utf8_quotes_actual_sql_metacharacters_without_touching_patterns() {
        let codec = Codec::new(resolve(None, None).unwrap().charset);
        let mut output = Vec::new();
        codec
            .literal("中'\\\0%_\n", &mut output, false, 100)
            .unwrap();
        assert_eq!(output, "'中\\'\\\\\\0%_\\n'".as_bytes());
        output.clear();
        codec
            .literal("中'\\\0%_\n", &mut output, true, 100)
            .unwrap();
        assert_eq!(output, "'中''\\\0%_\n'".as_bytes());
    }
    #[test]
    fn swedish_national_replacements_use_encoded_not_unicode_metacharacters() {
        let codec = Codec::new(resolve(Some("swe7"), None).unwrap().charset);
        let mut output = Vec::new();
        codec.literal("Ö", &mut output, false, 100).unwrap();
        assert_eq!(output, b"'\\\\'");
        assert_eq!(codec.decode(b"\\").unwrap(), "Ö");
        assert!(matches!(
            codec.encode("\\", &mut Vec::new(), 100),
            Err(CodecError::Encode { .. })
        ));
    }

    #[test]
    fn adjacent_sql_metacharacters_keep_exact_bytes_at_the_capacity_limit() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"", b""),
            (b"plain", b"plain"),
            (b"''", b"\\'\\'"),
            (b"a''z", b"a\\'\\'z"),
            (b"\0\n\r\x1a\\'\"", b"\\0\\n\\r\\Z\\\\\\'\\\""),
        ];
        for &(input, expected) in cases {
            let mut output = b"prefix".to_vec();
            let limit = output.len() + expected.len();
            escaped::<1>(input, &mut output, limit).unwrap();
            assert_eq!(&output[6..], expected);
        }
    }

    #[test]
    fn sql_fragment_markers_keep_exact_bytes_across_ordinary_span_lengths() {
        let markers: &[(&[u8], &[u8])] = &[
            (b"\0", b"\\0"),
            (b"\n", b"\\n"),
            (b"\r", b"\\r"),
            (b"\x1a", b"\\Z"),
            (b"\\", b"\\\\"),
            (b"'", b"\\'"),
            (b"\"", b"\\\""),
            (b"\x60", b"\x60"),
            (b"\x01", b"\x01"),
            (b"\t", b"\t"),
            (b"\x1f", b"\x1f"),
            (b"\x7f", b"\x7f"),
            ("中😀".as_bytes(), "中😀".as_bytes()),
        ];
        for length in [0, 1, 15, 16, 17, 63, 4095, 4096] {
            for &(marker, encoded) in markers {
                let mut input = vec![b'a'; length];
                input.extend_from_slice(marker);
                input.extend_from_slice(&[b'z'; 17]);
                let mut expected = vec![b'a'; length];
                expected.extend_from_slice(encoded);
                expected.extend_from_slice(&[b'z'; 17]);
                let mut actual = Vec::new();
                escaped::<1>(&input, &mut actual, expected.len()).unwrap();
                assert_eq!(actual, expected, "length={length}, marker={marker:?}");

                for mode in [2, 3] {
                    let mut expected = vec![b'a'; length];
                    if marker == if mode == 2 { b"'" } else { b"\x60" } {
                        expected.extend_from_slice(marker);
                    }
                    expected.extend_from_slice(marker);
                    expected.extend_from_slice(&[b'z'; 17]);
                    actual.clear();
                    if mode == 2 {
                        escaped::<2>(&input, &mut actual, expected.len()).unwrap();
                    } else {
                        escaped::<3>(&input, &mut actual, expected.len()).unwrap();
                    }
                    assert_eq!(actual, expected, "mode={mode}, length={length}");
                }
            }
        }
    }

    #[test]
    fn long_sql_spans_preserve_failure_prefix_and_required_size() {
        let mut input = vec![b'a'; 32];
        input.push(b'\n');
        input.extend_from_slice(&[b'b'; 48]);
        input.push(b'"');
        let mut complete = b"prefix".to_vec();
        complete.extend_from_slice(&[b'a'; 32]);
        complete.extend_from_slice(b"\\n");
        complete.extend_from_slice(&[b'b'; 48]);
        complete.extend_from_slice(b"\\\"");
        for (limit, required, saved) in [(37, 38, 6), (39, 40, 38), (87, 88, 40), (89, 90, 88)] {
            let mut actual = b"prefix".to_vec();
            let error = escaped::<1>(&input, &mut actual, limit).unwrap_err();
            assert!(matches!(error, WireError::Limit { required: n, limit: l }
                if n == required && l == limit));
            assert_eq!(actual, complete[..saved]);
        }
        let mut actual = b"prefix".to_vec();
        escaped::<1>(&input, &mut actual, complete.len()).unwrap();
        assert_eq!(actual, complete);

        let mut input = vec![b'a'; 32];
        input.extend_from_slice(b"''\\\"");
        input.extend_from_slice(&[b'z'; 17]);
        let mut expected = vec![b'a'; 32];
        expected.extend_from_slice(b"\\'\\'\\\\\\\"");
        expected.extend_from_slice(&[b'z'; 17]);
        let mut actual = Vec::new();
        escaped::<1>(&input, &mut actual, expected.len()).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn adjacent_sql_delimiters_keep_the_selected_quoting_mode() {
        let mut doubled = Vec::new();
        escaped::<2>(b"''\\", &mut doubled, 5).unwrap();
        assert_eq!(doubled, b"''''\\");
        let mut identifier = Vec::new();
        escaped::<3>(b"``'", &mut identifier, 5).unwrap();
        assert_eq!(identifier, b"````'");
        let mut unquoted = Vec::new();
        escaped::<0>(b"'\\", &mut unquoted, 2).unwrap();
        assert_eq!(unquoted, b"'\\");
    }

    #[test]
    fn empty_sql_spans_do_not_hide_an_already_exceeded_limit() {
        for input in [b"".as_slice(), b"''".as_slice()] {
            let mut output = b"prefix".to_vec();
            let error = escaped::<1>(input, &mut output, 5).unwrap_err();
            assert!(matches!(
                error,
                WireError::Limit {
                    required: 6,
                    limit: 5
                }
            ));
            assert_eq!(output, b"prefix");
        }
        let mut output = b"prefix".to_vec();
        let error = escaped::<1>(b"a'", &mut output, 5).unwrap_err();
        assert!(matches!(
            error,
            WireError::Limit {
                required: 7,
                limit: 5
            }
        ));
        assert_eq!(output, b"prefix");
    }

    #[test]
    fn adjacent_escape_failure_keeps_the_written_prefix_and_exact_required_size() {
        let mut output = b"prefix".to_vec();
        let error = escaped::<1>(b"''", &mut output, 8).unwrap_err();
        assert!(matches!(
            error,
            WireError::Limit {
                required: 10,
                limit: 8
            }
        ));
        assert_eq!(output, b"prefix\\'");
    }
}
