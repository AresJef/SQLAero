//! Shared allocation-free numeric spelling, without a target's SQL/JSON policy.

/// The existing compact integer formatter; it borrows its fixed stack buffer.
pub use itoa::Buffer as IntegerBuffer;
/// Integer types admitted by the existing native formatter.
pub use itoa::Integer;

const DECIMAL_PAIRS: [[u8; 2]; 100] = {
    let mut pairs = [[0; 2]; 100];
    let mut value = 0;
    while value < pairs.len() {
        pairs[value] = [b'0' + (value / 10) as u8, b'0' + (value % 10) as u8];
        value += 1;
    }
    pairs
};

/// The caller has established that the value fits in two decimal digits.
#[inline]
pub(crate) fn decimal_pair(value: u8) -> [u8; 2] {
    DECIMAL_PAIRS[usize::from(value)]
}

/// One stack-owned shortest-roundtrip binary64 formatter.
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
