#![expect(
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
use super::*;

const KEY: &str = "forge-secret-envelope-test-master-key";

fn key(value: &str) -> MasterKey {
    MasterKey::new(value).unwrap()
}

#[test]
fn subkeys_are_deterministic_per_label() {
    let master = MasterKey::generate();
    let first = master.derive_subkey("aster-forge/test/v1");
    assert_eq!(*first, *master.derive_subkey("aster-forge/test/v1"));
    assert_ne!(*first, *master.derive_subkey("aster-forge/test/v2"));
    assert_ne!(
        *first,
        *MasterKey::generate().derive_subkey("aster-forge/test/v1")
    );
}

fn problem(value: &str) -> Option<MasterKeyProblem> {
    MasterKey::new(value).err()
}

/// 32 distinct-enough printable characters, varied by length.
fn key_of_len(len: usize) -> String {
    "abcdefghijklmnopqrstuvwxyz0123456789"
        .chars()
        .cycle()
        .take(len)
        .collect()
}

#[test]
fn keys_and_errors_are_redacted() {
    let key = key(KEY);
    for text in [
        format!("{key:?}"),
        format!("{key}"),
        format!("{:?}", MasterKey::new(format!(" {KEY}")).unwrap_err()),
        MasterKey::new(format!(" {KEY}")).unwrap_err().to_string(),
        format!("{:?}", "bad".parse::<MasterKey>().unwrap_err()),
        "bad".parse::<MasterKey>().unwrap_err().to_string(),
    ] {
        assert!(!text.contains(KEY), "{text}");
    }
}

/// `FromStr` applies `MasterKey::new`'s rules and refuses with the typed problem.
#[test]
fn master_key_parses_from_str_with_the_same_rules() {
    assert_eq!(KEY.parse::<MasterKey>().expect("valid key"), key(KEY));
    let error = format!(" {KEY} ").parse::<MasterKey>().expect_err("padded");
    assert_eq!(error, MasterKeyProblem::SurroundingWhitespace);
    assert!(!error.to_string().contains(KEY));
}

#[cfg(feature = "serde")]
#[test]
fn serde_round_trips_and_validates_without_echoing_the_key() {
    let master = key(KEY);
    let json = serde_json::to_string(&master).expect("serialize");
    assert_eq!(
        json,
        format!("\"{KEY}\""),
        "config serialization stores the key"
    );
    let round_trip: MasterKey = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(round_trip, master);

    let error =
        serde_json::from_str::<MasterKey>(&format!("\" {KEY} \"")).expect_err("padded key refused");
    let text = error.to_string();
    assert!(text.contains("starts or ends with whitespace"), "{text}");
    assert!(!text.contains(KEY), "{text}");
    let error = serde_json::from_str::<MasterKey>("123").expect_err("not a string");
    assert!(
        error.to_string().contains("expected a master key string"),
        "{error}"
    );
    assert!(!error.to_string().contains(KEY), "{error}");
}

#[test]
fn length_boundaries() {
    assert_eq!(problem(&key_of_len(31)), Some(MasterKeyProblem::TooShort));
    assert_eq!(problem(&key_of_len(32)), None);
    assert_eq!(problem(&key_of_len(33)), None);
    assert_eq!(problem(&key_of_len(1024)), None);
    assert_eq!(problem(&key_of_len(1025)), Some(MasterKeyProblem::TooLong));
    assert_eq!(problem(""), Some(MasterKeyProblem::TooShort));
    // Whitespace is named before length: a padded short key is reported
    // for the padding, not only its length.
    assert_eq!(
        problem(" short "),
        Some(MasterKeyProblem::SurroundingWhitespace)
    );
    assert_eq!(
        problem(&format!("{} ", key_of_len(1100))),
        Some(MasterKeyProblem::SurroundingWhitespace)
    );
}

#[test]
fn encodings_whitespace_and_weak_keys_are_rejected() {
    let valid = key_of_len(40);
    for (value, expected) in [
        (format!(" {valid}"), MasterKeyProblem::SurroundingWhitespace),
        (
            format!("{valid}\n"),
            MasterKeyProblem::SurroundingWhitespace,
        ),
        (
            format!("{valid}\t"),
            MasterKeyProblem::SurroundingWhitespace,
        ),
        (format!("{valid}é"), MasterKeyProblem::InvalidCharacter),
        (
            format!("{valid}\u{7f}x"),
            MasterKeyProblem::InvalidCharacter,
        ),
        (format!("ab\tcd{valid}"), MasterKeyProblem::InvalidCharacter),
        ("a".repeat(64), MasterKeyProblem::Weak),
        ("abcdefg".repeat(10), MasterKeyProblem::Weak),
    ] {
        assert_eq!(problem(&value), Some(expected), "{value:?}");
    }
    // Inner spaces and exactly the distinct minimum are fine.
    assert_eq!(
        problem(&format!("{} {}", key_of_len(20), key_of_len(20))),
        None
    );
    assert_eq!(problem(&"abcdefgh".repeat(4)), None);
}

#[test]
fn generated_keys_are_valid_random_hex() {
    let first = MasterKey::generate();
    let second = MasterKey::generate();
    assert_eq!(first.expose_secret().len(), 64);
    assert!(
        first
            .expose_secret()
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    assert_ne!(first, second);
    assert_eq!(MasterKey::new(first.expose_secret()).unwrap(), first);
}

#[test]
fn subkeys_match_hkdf_sha256_without_salt() {
    // RFC 5869 HKDF-SHA256, no salt, IKM = the key bytes, info = the
    // label; computed independently. Pins the derivation so persisted
    // values keyed by a subkey stay valid across releases.
    let subkey = key(KEY).derive_subkey("aster-forge/test/v1");
    assert_eq!(
        crate::bytes_to_hex(subkey.as_slice()),
        "7b0a13fa44c859cb78447e0c410f1c58a2000048afd4043ce091d10d696ce0e8"
    );
}

#[test]
fn distinct_character_boundary() {
    // 32 bytes either way: only the number of distinct characters differs.
    assert_eq!(
        problem(&"abcdefg".repeat(5)[..32]),
        Some(MasterKeyProblem::Weak)
    );
    assert_eq!(problem(&"abcdefgh".repeat(4)), None);
    assert_eq!(problem(&"abcdefghi".repeat(4)[..32]), None);
}

#[test]
fn whitespace_of_every_kind_is_refused_at_either_end() {
    let valid = key_of_len(40);
    for padding in [" ", "\t", "\n", "\r", "\r\n", "\u{a0}", "\u{3000}"] {
        assert_eq!(
            problem(&format!("{padding}{valid}")),
            Some(MasterKeyProblem::SurroundingWhitespace),
            "{padding:?}"
        );
        assert_eq!(
            problem(&format!("{valid}{padding}")),
            Some(MasterKeyProblem::SurroundingWhitespace),
            "{padding:?}"
        );
    }
    assert_eq!(problem(" "), Some(MasterKeyProblem::SurroundingWhitespace));
    assert_eq!(
        problem(&" ".repeat(40)),
        Some(MasterKeyProblem::SurroundingWhitespace)
    );
}

#[test]
fn keys_in_the_shapes_products_configure_are_accepted() {
    // `random_hex_secret` in both products: 32 random bytes as lowercase hex.
    assert_eq!(
        problem("3f8a1c9e5b7d2046e1a9c3b5d7f80214365879abcdef0123456789abcdef0a1b"),
        None
    );
    // The products' test key.
    assert_eq!(problem(KEY), None);
    // `openssl rand -base64 32`.
    assert_eq!(problem("q3J9vX2mL8pR4tY7wZ1aB5cD6eF0gH+iK/jN2oP3sQ="), None);
}

#[test]
fn every_problem_is_actionable_and_never_echoes_the_key() {
    for (value, expected) in [
        ("short-secret-1234".to_string(), MasterKeyProblem::TooShort),
        (key_of_len(2000), MasterKeyProblem::TooLong),
        (
            format!("{} ", key_of_len(40)),
            MasterKeyProblem::SurroundingWhitespace,
        ),
        (
            format!("{}é", key_of_len(40)),
            MasterKeyProblem::InvalidCharacter,
        ),
        ("abcabcab".repeat(5), MasterKeyProblem::Weak),
    ] {
        let error = MasterKey::new(value.clone()).unwrap_err();
        assert_eq!(error, expected);
        let text = error.to_string();
        assert!(text.starts_with("invalid master key: "), "{text}");
        assert!(
            ["configure", "remove", "use"]
                .iter()
                .any(|remedy| text.contains(remedy)),
            "{text} names no remedy"
        );
        assert!(!text.contains(value.trim()), "{text}");
        assert!(!format!("{error:?}").contains(value.trim()));
    }
}

#[test]
fn equality_compares_whole_keys() {
    let base = key_of_len(40);
    assert_eq!(key(&base), key(&base));
    // Same length, one byte differs (first, middle, last).
    for index in [0, 20, 39] {
        let mut bytes = base.clone().into_bytes();
        bytes[index] = if bytes[index] == b'z' { b'y' } else { b'z' };
        let other = String::from_utf8(bytes).unwrap();
        assert_ne!(key(&base), key(&other), "{index}");
    }
    // A prefix is not equal, in either order.
    assert_ne!(key(&key_of_len(32)), key(&key_of_len(33)));
    assert_ne!(key(&key_of_len(33)), key(&key_of_len(32)));
}

#[test]
fn many_generated_keys_all_pass_validation() {
    for _ in 0..512 {
        let generated = MasterKey::generate();
        assert_eq!(problem(generated.expose_secret()), None);
    }
}
