#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::constant_time_eq;

#[test]
fn equal_inputs_match() {
    assert!(constant_time_eq(b"", b""));
    assert!(constant_time_eq(b"a", b"a"));
    let digest = [0xab_u8; 32];
    assert!(constant_time_eq(&digest, &digest.clone()));
}

#[test]
fn a_difference_at_any_position_refuses() {
    let expected = [0x5a_u8; 32];
    for position in 0..expected.len() {
        for flipped in [0x01_u8, 0x80, 0xff] {
            let mut candidate = expected;
            candidate[position] ^= flipped;
            assert!(
                !constant_time_eq(&expected, &candidate),
                "byte {position}, mask {flipped:#04x}"
            );
        }
    }
}

#[test]
fn different_lengths_refuse_including_prefixes_and_empty() {
    assert!(!constant_time_eq(b"", b"a"));
    assert!(!constant_time_eq(b"a", b""));
    assert!(!constant_time_eq(b"token", b"token-and-more"));
    assert!(!constant_time_eq(b"token-and-more", b"token"));
}

#[test]
fn binary_input_is_compared_byte_wise() {
    assert!(constant_time_eq(&[0, 255, 0], &[0, 255, 0]));
    assert!(!constant_time_eq(&[0, 255, 0], &[0, 255, 1]));
}
