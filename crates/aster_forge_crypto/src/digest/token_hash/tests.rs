//! The stored form and the comparison contract of [`TokenHash`] (moved from
//! `aster_forge_external_auth`, #434, #437).
#![expect(clippy::string_slice, reason = "test code: a panic fails the test")]

use super::TokenHash;

#[test]
fn token_hash_is_sha256_hex() {
    // FIPS 180-2 vector for "abc".
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(TokenHash::of("abc").as_str(), abc);
    assert_eq!(
        TokenHash::of("").as_str(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn token_hash_persists_as_its_string_and_compares_with_the_stored_column() {
    let stored: String = TokenHash::of("browser-proof").into();
    assert_eq!(stored, TokenHash::of("browser-proof").as_str());
    assert_eq!(stored.len(), 64);
    // `PartialEq<str>` and `PartialEq<&str>`, the hash on the left.
    assert_eq!(TokenHash::of("browser-proof"), *stored.as_str());
    assert_eq!(TokenHash::of("browser-proof"), stored.as_str());
    assert_eq!(
        TokenHash::of("browser-proof"),
        TokenHash::of("browser-proof")
    );
}

#[test]
fn token_hash_refuses_everything_but_its_own_stored_form() {
    let hash = TokenHash::of("browser-proof");
    let stored = hash.as_str().to_owned();
    let mut last_changed = stored.clone();
    last_changed.replace_range(63.., if stored.ends_with('0') { "1" } else { "0" });
    for other in [
        // The raw token is not its hash.
        "browser-proof".to_owned(),
        // Another token's hash.
        TokenHash::of("browser-proof2").as_str().to_owned(),
        // The stored form is lowercase hex; another case is another value.
        stored.to_ascii_uppercase(),
        // A truncated, an extended and an empty column.
        stored[..63].to_owned(),
        format!("{stored}0"),
        String::new(),
        last_changed,
    ] {
        assert_ne!(hash, other.as_str(), "{other:?}");
    }
    assert_ne!(hash, TokenHash::of("browser-proof2"));
}
