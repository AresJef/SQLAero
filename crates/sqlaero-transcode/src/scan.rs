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
    scan(bytes, |byte| matches!(byte, 0x00..=0x1F | b'"' | b'\\'))
}

/// Find the first byte that needs escaping in a MySQL string literal.
/// With backslash escapes disabled, only the single quote needs escaping.
/// This scans raw bytes. The caller must use an encoding where each matched
/// byte represents a standalone character, such as UTF-8. Do not scan Shift_JIS
/// or GBK directly because a matching byte can be a multibyte trail byte.
pub fn scan_mysql_text(bytes: &[u8], no_backslash: bool) -> TextScan {
    if no_backslash {
        scan(bytes, |byte| byte == b'\'')
    } else {
        scan(bytes, |byte| {
            matches!(byte, 0 | b'\n' | b'\r' | 0x1A | b'\\' | b'\'' | b'"')
        })
    }
}

fn scan(bytes: &[u8], needs_escape: impl FnMut(u8) -> bool) -> TextScan {
    bytes
        .iter()
        .copied()
        .position(needs_escape)
        .map_or(TextScan::Clean, TextScan::FirstEscape)
}
