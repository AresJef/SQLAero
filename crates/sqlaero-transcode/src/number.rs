//! Shared allocation-free numeric spelling, without a target's rendering policy.

/// The existing compact integer formatter; it borrows its fixed stack buffer.
pub use itoa::Buffer as IntegerBuffer;
/// Integer types admitted by the existing native formatter.
pub use itoa::Integer;

/// One stack-owned shortest-roundtrip binary32 and binary64 formatter.
pub struct FloatBuffer(zmij::Buffer);

impl Default for FloatBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl FloatBuffer {
    /// Prepare only native stack storage, without an allocation.
    #[inline]
    pub fn new() -> Self {
        Self(zmij::Buffer::new())
    }

    /// Spell a finite binary32 value without widening it first.
    #[inline]
    pub fn format_f32(&mut self, value: f32) -> Option<&str> {
        value.is_finite().then(|| self.0.format_finite(value))
    }

    /// Return the exact finite spelling or the source's nonfinite category.
    /// The target chooses null/rejection and any SQL numeric-category suffix.
    #[inline]
    pub fn format(&mut self, value: f64) -> Option<&str> {
        if value.is_finite() {
            Some(self.0.format_finite(value))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary32_spelling_preserves_bits() {
        let mut buffer = FloatBuffer::new();
        for value in [
            -0.0,
            0.0,
            f32::MIN_POSITIVE,
            f32::MAX,
            -f32::MAX,
            1.0 + f32::EPSILON,
            0.1_f32,
        ] {
            let text = buffer.format_f32(value).unwrap();
            assert_eq!(text.parse::<f32>().unwrap().to_bits(), value.to_bits());
        }
        assert_eq!(buffer.format_f32(0.1), Some("0.1"));
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(buffer.format_f32(value), None);
        }
    }

    #[test]
    fn finite_values_roundtrip_original_binary64_bits_including_negative_zero() {
        let mut formatter = FloatBuffer::new();
        for value in [
            0.0,
            -0.0,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            f64::MAX,
            -f64::MAX,
            0.1,
            16777217.0,
        ] {
            let parsed = formatter.format(value).unwrap().parse::<f64>().unwrap();
            assert_eq!(parsed.to_bits(), value.to_bits());
        }
        let mut bits = 7_u64;
        for _ in 0..4096 {
            bits = bits.wrapping_mul(6364136223846793005).wrapping_add(1);
            let value = f64::from_bits(bits);
            if value.is_finite() {
                assert_eq!(
                    formatter
                        .format(value)
                        .unwrap()
                        .parse::<f64>()
                        .unwrap()
                        .to_bits(),
                    bits
                );
            } else {
                assert!(formatter.format(value).is_none());
            }
        }
    }

    #[test]
    fn nonfinite_facts_do_not_silently_choose_a_target_null_policy() {
        let mut formatter = FloatBuffer::new();
        for value in [f64::NAN, f64::INFINITY, -f64::INFINITY] {
            assert!(formatter.format(value).is_none());
        }
    }
}
