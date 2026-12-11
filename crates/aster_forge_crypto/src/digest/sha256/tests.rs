#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::Sha256Hasher;
use crate::sha256_hex;

/// FIPS 180-2's "abc", whole or in pieces, and the empty input.
#[test]
fn update_hashes_the_concatenation() {
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let mut whole = Sha256Hasher::new();
    whole.update(b"abc");
    assert_eq!(whole.finalize_hex(), abc);
    let mut pieces = Sha256Hasher::new();
    pieces.update(b"a").update(b"").update(b"bc");
    assert_eq!(pieces.finalize_hex(), abc);
    assert_eq!(Sha256Hasher::new().finalize_hex(), sha256_hex(b""));
    assert_eq!(Sha256Hasher::default().finalize_hex(), sha256_hex(b""));
}

/// A framed field is its `u64` big-endian length, then its bytes. The value was computed outside
/// Rust: `sha256(b"tag" + u64be(2) + b"ab" + u64be(0) + u64be(1) + b"c")`.
#[test]
fn a_framed_field_is_its_length_then_its_bytes() {
    let mut framed = Sha256Hasher::new();
    framed
        .update(b"tag")
        .update_framed(b"ab")
        .update_framed(b"")
        .update_framed(b"c");
    let mut manual = Sha256Hasher::new();
    manual
        .update(b"tag")
        .update(&2_u64.to_be_bytes())
        .update(b"ab")
        .update(&0_u64.to_be_bytes())
        .update(&1_u64.to_be_bytes())
        .update(b"c");
    let expected = "17fd6b48901bd5f0aade543613cede57af70340d9f74ed7494c16e27279d8ce3";
    assert_eq!(framed.finalize_hex(), expected);
    assert_eq!(manual.finalize_hex(), expected);
}

/// The same bytes split differently between framed fields, or an empty field added, give
/// another digest; unframed, they would collide.
#[test]
fn framing_separates_field_boundaries() {
    let framed = |fields: &[&[u8]]| {
        let mut hasher = Sha256Hasher::new();
        for field in fields {
            hasher.update_framed(field);
        }
        hasher.finalize()
    };
    let unframed = |fields: &[&[u8]]| {
        let mut hasher = Sha256Hasher::new();
        for field in fields {
            hasher.update(field);
        }
        hasher.finalize()
    };
    let cases: [&[&[u8]]; 4] = [&[b"ab", b"c"], &[b"a", b"bc"], &[b"abc"], &[b"abc", b""]];
    let digests: Vec<_> = cases.iter().map(|fields| framed(fields)).collect();
    for (index, digest) in digests.iter().enumerate() {
        assert!(!digests[..index].contains(digest), "case {index} collides");
    }
    assert_eq!(unframed(cases[0]), unframed(cases[1]));
}

/// `finalize_hex` is the lowercase hex of `finalize`, and a clone continues independently.
#[test]
fn hex_matches_bytes_and_clones_are_independent() {
    let mut first = Sha256Hasher::new();
    first.update(b"prefix");
    let mut second = first.clone();
    first.update(b"-one");
    second.update(b"-two");
    let first_bytes = first.clone().finalize();
    assert_eq!(first.finalize_hex(), crate::bytes_to_hex(&first_bytes));
    assert_eq!(first_bytes.len(), 32);
    assert_eq!(second.finalize_hex(), sha256_hex(b"prefix-two"));
}

#[test]
fn debug_shows_no_state() {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"secret input");
    assert_eq!(format!("{hasher:?}"), "Sha256Hasher(..)");
}

#[test]
fn sha256_hex_matches_known_vectors_and_binary_input() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(&[0x00, 0xff, 0x10]),
        "2da45f2cd1f9c8e69a67abf7a6b26c282533d0a7686787a9533265418680d4d2"
    );
}
