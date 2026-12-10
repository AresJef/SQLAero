//! Single-pass byte scans for text escape boundaries.

/// Whether a byte slice contains a byte that needs escaping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextScan {
    /// Every byte can pass through the escaping step unchanged.
    Clean,
    /// Zero-based byte offset of the first byte that needs escaping.
    FirstEscape(usize),
}

/// Find the first byte that needs escaping in a JSON string.
/// The caller owns UTF-8 validation.
pub fn scan_json_text(bytes: &[u8]) -> TextScan {
    scan(
        bytes,
        |word| below(word, 0x20) | equal(word, b'"') | equal(word, b'\\'),
        |byte| matches!(byte, 0x00..=0x1F | b'"' | b'\\'),
    )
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

const fn splat(byte: u8) -> u64 {
    u64::from_ne_bytes([byte; 8])
}

#[inline]
fn below(word: u64, limit: u8) -> u64 {
    word.wrapping_sub(splat(limit)) & !word & splat(0x80)
}

#[inline]
fn equal(word: u64, byte: u8) -> u64 {
    below(word ^ splat(byte), 1)
}

#[inline]
fn scan(
    bytes: &[u8],
    word_matches: impl Fn(u64) -> u64,
    needs_escape: impl FnMut(u8) -> bool,
) -> TextScan {
    let (words, tail) = bytes.as_chunks::<8>();
    for (index, bytes) in words.iter().enumerate() {
        let matches = word_matches(u64::from_le_bytes(*bytes));
        if matches != 0 {
            // A borrow can mark a higher byte only after an actual match.
            // Little-endian lane order makes the first set bit exact.
            return TextScan::FirstEscape(index * 8 + matches.trailing_zeros() as usize / 8);
        }
    }
    tail.iter()
        .copied()
        .position(needs_escape)
        .map_or(TextScan::Clean, |index| {
            TextScan::FirstEscape(words.len() * 8 + index)
        })
}
