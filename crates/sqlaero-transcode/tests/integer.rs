//! Exact magnitude bit lengths across the supported native layouts.

use sqlaero_transcode::integer::{DecimalDigits, Digits, Error, validate_canonical_digits};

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

#[test]
fn owned_words_normalize_padding_and_decimal_carries() {
    assert!(matches!(
        DecimalDigits::from_words(Vec::new()),
        Err(Error::Representation)
    ));
    for (words, expected) in [
        (vec![0], vec![0]),
        (vec![0; 12], vec![0]),
        (vec![999_999_999, 0, 0], vec![999_999_999]),
        (vec![1_000_000_000], vec![0, 1]),
        (vec![0xa7640001, 0x0de0b6b3, 0], vec![1, 0, 1]),
    ] {
        let mut conversion = DecimalDigits::from_words(words).unwrap();
        assert!(!conversion.step(0).unwrap());
        while !conversion.step(1).unwrap() {
            assert!(conversion.groups().is_none());
        }
        assert_eq!(conversion.into_groups().unwrap(), expected);
    }
}

#[test]
fn owned_words_match_borrowed_digits_after_the_copy_budget() {
    for bits in [1_usize, 127, 128, 129, 255, 256, 257, 1024, 4097] {
        let count = bits.div_ceil(32);
        let mut words = vec![u32::MAX; count];
        words[count - 1] >>= count * 32 - bits;
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let digits = Digits::new(&bytes, 32, 4, true, true).unwrap();
        assert_eq!(digits.bit_len().unwrap(), bits);
        for budget in [1, 7, 16384] {
            let mut borrowed = DecimalDigits::new(digits).unwrap();
            if bits > 256 {
                assert!(!borrowed.step(count).unwrap());
            }
            let mut padded = words.clone();
            padded.extend_from_slice(&[0, 0]);
            let mut owned = DecimalDigits::from_words(padded).unwrap();
            loop {
                let done = owned.step(budget).unwrap();
                assert_eq!(done, borrowed.step(budget).unwrap());
                assert_eq!(owned.groups(), borrowed.groups());
                if done {
                    break;
                }
            }
        }
    }
}
