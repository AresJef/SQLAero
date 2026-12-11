//! Exact magnitude bit lengths across the supported native layouts.

use sqlaero_transcode::integer::{Digits, Error, validate_canonical_digits};

#[test]
fn canonical_decimal_fragments_preserve_zero_and_reject_invalid_extensions() {
    assert_eq!(validate_canonical_digits(false, false, "0"), Ok(true));
    assert_eq!(validate_canonical_digits(false, false, "1230"), Ok(false));
    assert_eq!(validate_canonical_digits(true, false, "0009"), Ok(false));
    for fragment in ["", "٠", "１２", "2e3", "+1", "-1", " 1", "1\n", "00", "012"] {
        assert!(validate_canonical_digits(false, false, fragment).is_err());
    }
    for fragment in ["", "1é", "-5"] {
        assert!(validate_canonical_digits(true, false, fragment).is_err());
    }
    for fragment in ["0", "1", "123"] {
        assert!(validate_canonical_digits(true, true, fragment).is_err());
    }
}

#[test]
fn bit_length_reads_the_highest_significant_native_digit() {
    // Radix 2^15: (2^15 * 5 + 1) has 18 bits even with extra high zero digits.
    for (bytes, least_first, little_endian) in [
        ([1, 0, 5, 0, 0, 0], true, true),
        ([0, 1, 0, 5, 0, 0], true, false),
        ([0, 0, 5, 0, 1, 0], false, true),
        ([0, 0, 0, 5, 0, 1], false, false),
    ] {
        let digits = Digits::new(&bytes, 15, 2, least_first, little_endian).unwrap();
        assert_eq!(digits.bit_len().unwrap(), 18);
    }
    let mut words = [0; 32];
    words[28] = 1 << 5;
    let digits = Digits::new(&words, 30, 4, true, true).unwrap();
    assert_eq!(digits.bit_len().unwrap(), 216);
    words[28] = 1 << 6;
    let digits = Digits::new(&words, 30, 4, true, true).unwrap();
    assert_eq!(digits.bit_len().unwrap(), 217);
}

#[test]
fn bit_length_handles_zero_and_checks_the_digits_it_reads() {
    for zero in [&[][..], &[0, 0, 0, 0][..]] {
        assert_eq!(
            Digits::new(zero, 15, 2, true, true)
                .unwrap()
                .bit_len()
                .unwrap(),
            0
        );
    }
    let digits = Digits::new(&[0, 0x80], 15, 2, true, true).unwrap();
    assert!(matches!(digits.bit_len(), Err(Error::Representation)));
}
