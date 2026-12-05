//! Fallible UTF-8 conversion of bounded native codepoint blocks.

use crate::buffer::CapacityError;

/// A source codepoint or scratch-capacity failure, with native coordinates.
#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    /// A surrogate or value outside the Unicode scalar range.
    #[error("invalid Unicode codepoint U+{point:04X} at source index {index}")]
    CodePoint {
        /// Zero-based index within the current source block.
        index: usize,
        /// Original source value; no repair or surrogate pairing is performed.
        point: u32,
    },
    /// Checked scratch capacity or allocation failed.
    #[error(transparent)]
    Capacity(#[from] CapacityError),
}

fn prepare(output: &mut String, items: usize, width: usize) -> Result<(), CapacityError> {
    let required = items.checked_mul(width).ok_or(CapacityError::Limit {
        required: usize::MAX,
        limit: usize::MAX,
    })?;
    output.clear();
    output.try_reserve(required)?;
    Ok(())
}

/// Convert Latin-1 codepoint bytes, without treating them as encoded UTF-8.
/// The caller supplies a bounded block and owns the reusable scratch buffer.
/// # Errors
/// Returns checked capacity or allocation failure.
pub fn latin1(source: &[u8], output: &mut String) -> Result<(), CapacityError> {
    prepare(output, source.len(), 2)?;
    for &point in source {
        output.push(char::from(point));
    }
    Ok(())
}

/// Convert scalar codepoints exactly; paired source surrogates remain invalid.
/// Scratch is private and must only be consumed after success. Each call is
/// bounded by the adapter's block contract; no Python callback is made here.
/// # Errors
/// Returns the first invalid source position or actual scratch-capacity failure.
pub fn codepoints<T: Copy + Into<u32>>(
    source: &[T],
    output: &mut String,
) -> Result<(), EncodeError> {
    prepare(output, source.len(), 4)?;
    // SAFETY: the String remains empty while writing unused allocation. Only
    // the complete, initialized UTF-8 prefix is published after the loop.
    let bytes = unsafe { output.as_mut_vec() };
    let start = bytes.as_mut_ptr();
    let mut written = 0;
    for (index, point) in source.iter().copied().enumerate() {
        let point = point.into();
        let value = char::from_u32(point).ok_or(EncodeError::CodePoint { index, point })?;
        let mut encoded = [0; 4];
        let width = value.encode_utf8(&mut encoded).len();
        // SAFETY: at most four bytes were used for each preceding codepoint,
        // and prepare reserved four per input. This unaligned byte array fits
        // even on the last iteration. Any padding is overwritten or discarded.
        unsafe { start.add(written).cast::<[u8; 4]>().write(encoded) };
        written += width;
    }
    // SAFETY: written counts only concatenated complete UTF-8 encodings.
    unsafe { bytes.set_len(written) };
    Ok(())
}
