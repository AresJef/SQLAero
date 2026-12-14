//! Little-endian MySQL VECTOR fields with per-value dimensions.
#![deny(unsafe_code)]

use super::decode::{ContentError, finite_f32};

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
