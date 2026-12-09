use super::HmacSha256Key;
use crate::{HmacAlgorithm, bytes_to_hex, hmac_sign};

/// The tag is HMAC-SHA-256 under the key as given: the value was computed outside Rust.
#[test]
fn the_tag_is_pinned() {
    let key = HmacSha256Key::new(&[0x42; 32]).unwrap();
    assert_eq!(
        key.mac_hex(&[b"code\n", b"com.example.email-code", b"\n", b"123456"]),
        "dfab4c9091f14b8da6aada5fca7beaa6a2f60655cc141739eaa51fc6a7f3ac74"
    );
    assert_eq!(
        bytes_to_hex(&key.mac(&[b"code\ncom.example.email-code\n123456"])[..]),
        "dfab4c9091f14b8da6aada5fca7beaa6a2f60655cc141739eaa51fc6a7f3ac74",
        "the raw tag is the same tag"
    );
}

/// The zero-padded block gives HMAC under the unpadded key, for every accepted length, and the
/// parts are concatenated whatever their split.
#[test]
fn every_accepted_length_matches_hmac_under_the_key_itself() {
    for length in [32_u8, 33, 48, 63, 64] {
        let secret: Vec<u8> = (0..length).map(|index| index ^ 0x5a).collect();
        let key = HmacSha256Key::new(&secret).unwrap();
        let expected = bytes_to_hex(
            hmac_sign(HmacAlgorithm::Sha256, &secret, b"part-onepart-two")
                .unwrap()
                .as_bytes(),
        );
        assert_eq!(
            key.mac_hex(&[b"part-one", b"part-two"]),
            expected,
            "{length}"
        );
        assert_eq!(key.mac_hex(&[b"part-onepart-two"]), expected, "{length}");
        assert_eq!(
            key.mac_hex(&[b"", b"part-", b"onepart-two", b""]),
            expected,
            "{length}"
        );
    }
}

#[test]
fn keys_outside_32_to_64_bytes_are_refused() {
    assert_eq!(HmacSha256Key::MIN_BYTES, 32);
    assert_eq!(HmacSha256Key::MAX_BYTES, 64);
    for length in [0, 1, 31, 65, 128] {
        assert!(HmacSha256Key::new(&vec![1; length]).is_none(), "{length}");
    }
}

/// Another key or other input gives another tag; no parts is the tag of the empty input.
#[test]
fn the_key_and_the_input_change_the_tag() {
    let key = HmacSha256Key::new(&[1; 32]).unwrap();
    let tag = key.mac_hex(&[b"input"]);
    assert_eq!(tag.len(), 64);
    assert_ne!(
        tag,
        HmacSha256Key::new(&[2; 32]).unwrap().mac_hex(&[b"input"])
    );
    assert_ne!(tag, key.mac_hex(&[b"inpuT"]));
    assert_eq!(
        key.mac_hex(&[]),
        bytes_to_hex(
            hmac_sign(HmacAlgorithm::Sha256, &[1; 32], b"")
                .unwrap()
                .as_bytes()
        )
    );
}

#[test]
fn debug_hides_the_key_and_clones_agree() {
    let key = HmacSha256Key::new(&[0x42; 32]).unwrap();
    let clone = key.clone();
    assert_eq!(format!("{key:?}"), "HmacSha256Key(..)");
    assert_eq!(clone.mac_hex(&[b"x"]), key.mac_hex(&[b"x"]));
}

/// The derived key is the master key's HKDF-SHA256 subkey for the label (pinned in
/// `master_key`'s tests); the tag under it was computed outside Rust.
#[cfg(feature = "master-key")]
#[test]
fn the_derived_key_is_the_labelled_subkey() {
    let master = crate::MasterKey::new("forge-secret-envelope-test-master-key").unwrap();
    let derived = HmacSha256Key::derive(&master, "aster-forge/test/v1");
    let subkey = master.derive_subkey("aster-forge/test/v1");
    assert_eq!(
        derived.mac_hex(&[b"part-one", b"part-two"]),
        HmacSha256Key::new(subkey.as_slice())
            .unwrap()
            .mac_hex(&[b"part-onepart-two"])
    );
    assert_eq!(
        derived.mac_hex(&[b"part-one", b"part-two"]),
        "ea52bd4b3ff070db152b49dd431b57c9b4e90ae4a4b85326d9fcf5b619593b97"
    );
    assert_ne!(
        derived.mac_hex(&[b"x"]),
        HmacSha256Key::derive(&master, "aster-forge/test/v2").mac_hex(&[b"x"])
    );
}
