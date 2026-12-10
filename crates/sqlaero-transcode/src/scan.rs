//! Portable word-at-a-time byte scans.

/// Whether a byte slice contains a matching byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextScan {
    /// No byte matches.
    Clean,
    /// Zero-based byte offset of the first matching byte.
    FirstEscape(usize),
}

/// Repeat a byte in all eight lanes.
#[inline(always)]
pub const fn splat(byte: u8) -> u64 {
    u64::from_ne_bytes([byte; 8])
}

/// Mark lanes below a limit in 0..=128 with their high bit.
/// A borrow may also mark higher lanes after a true match.
#[inline(always)]
pub const fn below(word: u64, limit: u8) -> u64 {
    word.wrapping_sub(splat(limit)) & !word & splat(0x80)
}

/// Mark lanes equal to the target with their high bit.
/// A borrow may also mark higher lanes after a true match.
#[inline(always)]
pub const fn equal(word: u64, target: u8) -> u64 {
    below(word ^ splat(target), 1)
}

/// Find the first match in little-endian lane order (earliest byte in the low lane).
/// The word mask must mark the first true match and must not mark any earlier
/// lane. A word with no matches must produce a zero mask.
/// The byte predicate checks the final zero to seven bytes in order.
/// An empty slice returns clean without invoking either predicate.
#[inline]
pub fn scan(bytes: &[u8], word: impl Fn(u64) -> u64, byte: impl FnMut(u8) -> bool) -> TextScan {
    let (words, tail) = bytes.as_chunks::<8>();
    for (index, bytes) in words.iter().enumerate() {
        let matches = word(u64::from_le_bytes(*bytes));
        if matches != 0 {
            return TextScan::FirstEscape(index * 8 + matches.trailing_zeros() as usize / 8);
        }
    }
    tail.iter()
        .copied()
        .position(byte)
        .map_or(TextScan::Clean, |index| {
            TextScan::FirstEscape(words.len() * 8 + index)
        })
}
