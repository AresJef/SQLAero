//! Little-endian MySQL VECTOR fields with per-value dimensions.
#![deny(unsafe_code)]

use super::decode::{ContentError, finite_f32};

/// Maximum number of binary32 elements in a writable VECTOR.
pub const MAX_VECTOR_DIMENSION: usize = 16_383;
/// Maximum byte count of a writable VECTOR.
pub const MAX_VECTOR_BYTES: usize = MAX_VECTOR_DIMENSION * 4;

/// Check the write extent before inspecting any element.
///
/// # Errors
/// Rejects empty, oversized or unaligned payloads.
pub fn validate_write_length(length: usize) -> Result<usize, ContentError> {
    if !(4..=MAX_VECTOR_BYTES).contains(&length) || !length.is_multiple_of(4) {
        return Err(ContentError("invalid MySQL VECTOR write length"));
    }
    Ok(length / 4)
}

/// Validate a bounded, nonempty little-endian VECTOR for writing.
///
/// # Errors
/// Rejects invalid lengths and non-finite values.
pub fn validate_write_bytes(raw: &[u8]) -> Result<usize, ContentError> {
    validate_write_length(raw.len())?;
    validate(raw)
}

/// Test complete little-endian words for subnormals in a validated block.
#[must_use]
pub fn has_subnormal(raw: &[u8]) -> bool {
    raw.as_chunks::<4>()
        .0
        .iter()
        .any(|word| f32::from_le_bytes(*word).is_subnormal())
}

/// Borrow a field and decode each finite element directly into the caller's sink.
/// The exact iterator length is the dimension, including for empty fields.
///
/// # Errors
/// Invalid byte lengths fail immediately. Non-finite elements fail on iteration.
pub fn elements(
    raw: &[u8],
) -> Result<impl ExactSizeIterator<Item = Result<f32, ContentError>>, ContentError> {
    let (words, remainder) = raw.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(ContentError("invalid MySQL VECTOR byte length"));
    }
    Ok(words
        .iter()
        .map(|word| finite_f32(f32::from_le_bytes(*word))))
}

/// Validate an entire field and return its actual dimension.
///
/// # Errors
/// Rejects partial elements, NaNs and infinities.
pub fn validate(raw: &[u8]) -> Result<usize, ContentError> {
    let values = elements(raw)?;
    let dimension = values.len();
    for value in values {
        value?;
    }
    Ok(dimension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_bounds_do_not_restrict_read_dimensions() {
        assert_eq!(validate(&[]).unwrap(), 0);
        for len in [0, 3, 5, 65536] {
            assert!(validate_write_bytes(&vec![0; len]).is_err());
        }
        for len in [4, 65532] {
            assert_eq!(validate_write_bytes(&vec![0; len]).unwrap(), len / 4);
        }
        assert!(validate_write_bytes(&f32::NAN.to_le_bytes()).is_err());
        assert!(!has_subnormal(&f32::MIN_POSITIVE.to_le_bytes()));
        assert!(has_subnormal(&(-f32::from_bits(1)).to_le_bytes()));
    }

    #[test]
    fn dimensions_and_finite_bits_are_per_field() {
        let values = [-0.0_f32, f32::from_bits(1), 1.25, -3.5];
        let raw = values.map(f32::to_le_bytes);
        for dim in 0..=values.len() {
            let field = raw[..dim].as_flattened();
            assert_eq!(validate(field).unwrap(), dim);
            let items = elements(field).unwrap();
            assert_eq!(items.len(), dim);
            for (actual, expected) in items.zip(values) {
                assert_eq!(actual.unwrap().to_bits(), expected.to_bits());
            }
        }
        for end in [1, 2, 3, 5] {
            assert!(validate(&raw.as_flattened()[..end]).is_err());
        }
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(validate([1.0_f32, bad].map(f32::to_le_bytes).as_flattened()).is_err());
        }
    }
}
