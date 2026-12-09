//! Capacity and UTF-8 invariants of stack formatting buffers.

use sqlaero_transcode::buffer::CapacityError;
use sqlaero_transcode::stack::{StackBuf, StackError};

#[test]
fn fills_the_exact_capacity_and_preserves_the_prefix_on_failure() {
    let mut buf = StackBuf::<5>::new();
    assert!(buf.is_empty());
    assert_eq!(buf.len(), 0);
    buf.push_str("é").unwrap();
    buf.push_byte(b':').unwrap();
    assert!(matches!(
        buf.push_bytes(b"abc"),
        Err(StackError::Capacity(CapacityError::Limit {
            required: 6,
            limit: 5
        }))
    ));
    assert_eq!(buf.as_str(), "é:");
    assert!(buf.push_padded_uint(2_u8, usize::MAX).is_err());
    assert_eq!(buf.as_str(), "é:");
    buf.push_bytes(b"ab").unwrap();
    assert_eq!(buf.len(), 5);
    assert_eq!(buf.as_bytes(), "é:ab".as_bytes());
    assert!(buf.push_byte(b'!').is_err());
    assert!(buf.push_str("a").is_err());
    assert!(matches!(
        buf.push_bytes(&[0xFF]),
        Err(StackError::Capacity(_))
    ));
    buf.push_bytes(b"").unwrap();
    assert_eq!(buf.as_str(), "é:ab");
}

#[test]
fn pads_to_a_minimum_width_without_truncating_wide_integers() {
    let mut buf = StackBuf::<50>::new();
    buf.push_padded_uint(7_u16, 4).unwrap();
    buf.push_byte(b':').unwrap();
    buf.push_padded_uint(u128::MAX, 1).unwrap();
    buf.push_byte(b':').unwrap();
    buf.push_padded_uint(0_i64, 0).unwrap();
    assert_eq!(
        buf.as_str(),
        "0007:340282366920938463463374607431768211455:0"
    );
    assert!(matches!(
        buf.push_padded_uint(-1_i32, 3),
        Err(StackError::NegativeInteger)
    ));
    assert_eq!(buf.len(), 46);
}

#[test]
fn rejects_invalid_utf8_and_accepts_complete_utf8() {
    let mut buf = StackBuf::<8>::new();
    buf.push_byte(0).unwrap();
    assert!(buf.push_byte(0xC3).is_err());
    assert!(buf.push_bytes(&[0xA9]).is_err());
    assert!(buf.push_bytes(&[0xED, 0xA0, 0x80]).is_err());
    assert_eq!(buf.as_str(), "\0");
    buf.push_bytes("é".as_bytes()).unwrap();
    buf.push_str("水").unwrap();
    assert_eq!(buf.as_str(), "\0é水");

    let mut empty = StackBuf::<0>::default();
    empty.push_str("").unwrap();
    assert!(empty.push_padded_uint(0_u8, 0).is_err());
    assert_eq!(empty.as_str(), "");
}
