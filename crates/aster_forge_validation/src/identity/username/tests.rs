//! Usernames under a policy, and login identifiers.

#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use crate::ValidationErrorKind;
use crate::email::NormalizedEmail;
use crate::identity::login::LoginIdentifier;
use crate::identity::username::{MAX_USERNAME_LEN, UsernamePolicy};

const POLICY: UsernamePolicy = UsernamePolicy::ASCII_4_TO_16;

fn kind(input: &str) -> Option<ValidationErrorKind> {
    POLICY.parse(input).err().map(|error| error.kind())
}

#[test]
fn length_boundaries_are_inclusive() {
    assert_eq!(kind("abc"), Some(ValidationErrorKind::TooShort));
    assert_eq!(kind("abcd"), None);
    assert_eq!(kind(&"a".repeat(16)), None);
    assert_eq!(kind(&"a".repeat(17)), Some(ValidationErrorKind::TooLong));
    assert_eq!(kind(""), Some(ValidationErrorKind::Empty));
    assert_eq!(kind("    "), Some(ValidationErrorKind::Empty));
}

#[test]
fn length_limits_count_bytes_and_policies_are_ascii_only() {
    const WIDE: UsernamePolicy = UsernamePolicy::new(1, MAX_USERNAME_LEN, "-");
    assert_eq!(WIDE.min_len(), 1);
    assert_eq!(WIDE.max_len(), MAX_USERNAME_LEN);
    assert!(WIDE.parse(&"a".repeat(MAX_USERNAME_LEN)).is_ok());
    assert_eq!(
        WIDE.parse(&"a".repeat(MAX_USERNAME_LEN + 1))
            .unwrap_err()
            .kind(),
        ValidationErrorKind::TooLong
    );
    // Non-ASCII is refused before the length rule, so bytes and characters never disagree here.
    assert_eq!(
        WIDE.parse(&"é".repeat(MAX_USERNAME_LEN / 2 + 1))
            .unwrap_err()
            .kind(),
        ValidationErrorKind::NonAscii
    );
}

#[test]
fn only_the_policy_charset_is_allowed() {
    for ok in ["alice", "Al_ce-01", "____", "a-b_c"] {
        assert_eq!(kind(ok), None, "{ok}");
    }
    for (bad, expected) in [
        ("ali ce", ValidationErrorKind::ForbiddenChar),
        ("ali.ce", ValidationErrorKind::ForbiddenChar),
        ("ali@ce", ValidationErrorKind::ForbiddenChar),
        ("alicé", ValidationErrorKind::NonAscii),
        ("ａｌｉｃｅ", ValidationErrorKind::NonAscii),
    ] {
        assert_eq!(kind(bad), Some(expected), "{bad}");
    }
    let dotted = UsernamePolicy::new(3, 8, ".");
    assert!(dotted.parse("a.b").is_ok());
    assert!(dotted.parse("a_b").is_err());
}

#[test]
fn surrounding_whitespace_is_trimmed_and_control_characters_rejected() {
    assert_eq!(POLICY.parse("  Alice  ").unwrap().as_str(), "alice");
    for bad in ["\talice", "alice\n", "al\u{0}ice", "ali\u{7f}ce"] {
        assert_eq!(kind(bad), Some(ValidationErrorKind::ControlChar), "{bad:?}");
    }
    let error = POLICY.parse("bad name!").unwrap_err();
    assert!(!error.to_string().contains("bad name"));
    assert_eq!(error.field(), "username");
}

#[test]
fn case_variants_are_one_lowercase_username() {
    let alice = POLICY.parse("alice").unwrap();
    for input in ["Alice", "ALICE", "alice", " aLiCe "] {
        let username = POLICY.parse(input).unwrap();
        assert_eq!(username, alice, "{input}");
        assert_eq!(username.as_str(), "alice", "{input}");
    }
}

#[test]
fn derived_usernames_follow_the_policy() {
    let derive = |hint: &str| {
        POLICY
            .derive(hint)
            .map(crate::identity::username::Username::into_string)
    };
    assert_eq!(derive("Alice.Smith").as_deref(), Some("alice-smith"));
    assert_eq!(derive("  John Doe  ").as_deref(), Some("john-doe"));
    assert_eq!(derive("-_alice_-").as_deref(), Some("alice"));
    assert_eq!(
        derive("averyveryverylongusername").as_deref(),
        Some("averyveryverylon")
    );
    assert_eq!(
        derive("abcdefghijklmno.p").as_deref(),
        Some("abcdefghijklmno")
    );
    assert_eq!(derive("ab"), None);
    assert_eq!(derive("李四"), None);
    let base = POLICY.parse("alicesmithjones1").unwrap();
    let candidate = POLICY.with_suffix(&base, "x7k2").unwrap();
    assert_eq!(candidate.as_str(), "alicesmithj-x7k2");
    assert!(candidate.as_str().len() <= POLICY.max_len());
    assert_eq!(POLICY.with_suffix(&base, &"x".repeat(16)), None);
}

/// The cut drops punctuation left next to the separator, never the whole base.
#[test]
fn suffix_candidates_keep_punctuation_only_bases_and_trim_only_at_the_cut() {
    let suffixed = |base: &str, suffix: &str| {
        POLICY
            .with_suffix(&POLICY.parse(base).unwrap(), suffix)
            .map(crate::identity::username::Username::into_string)
    };
    assert_eq!(suffixed("____", "1").as_deref(), Some("____-1"));
    assert_eq!(suffixed("-_-_", "x7").as_deref(), Some("-_-_-x7"));
    assert_eq!(
        suffixed("alicesmith-jones", "x7k2").as_deref(),
        Some("alicesmith-x7k2"),
        "the hyphen left at the cut is dropped"
    );
    assert_eq!(suffixed("_alice", "1").as_deref(), Some("_alice-1"));
    assert_eq!(
        suffixed("alice_", "1").as_deref(),
        Some("alice_-1"),
        "an uncut base keeps its trailing punctuation"
    );
    assert_eq!(
        suffixed("abcdefghijklm_", "1").as_deref(),
        Some("abcdefghijklm_-1"),
        "a base exactly filling the room is not cut"
    );
    assert_eq!(
        suffixed("abcdefghijklmn_", "1").as_deref(),
        Some("abcdefghijklmn-1"),
        "a cut ending in punctuation drops it"
    );
    assert_eq!(suffixed("alice", "1").as_deref(), Some("alice-1"));
    assert_eq!(
        suffixed("abcd", "x".repeat(11).as_str()).as_deref(),
        Some("abcd-xxxxxxxxxxx"),
        "exactly the maximum length"
    );
    assert_eq!(
        suffixed("abcd", "x".repeat(14).as_str()).as_deref(),
        Some("a-xxxxxxxxxxxxxx"),
        "one character of the base is the minimum stem"
    );
    assert_eq!(
        suffixed("abcd", "x".repeat(15).as_str()),
        None,
        "no room for a stem"
    );
    assert_eq!(
        suffixed("abcd", "x".repeat(16).as_str()),
        None,
        "the suffix alone is too long"
    );
}

#[test]
#[should_panic(expected = "ASCII punctuation")]
fn a_policy_with_non_punctuation_extras_panics_at_runtime() {
    let extra: &'static str = Box::leak(String::from("a").into_boxed_str());
    let _ = UsernamePolicy::new(4, 16, extra);
}

/// `~` is in no policy, so the released name of a deleted account (`~<id>`) never parses,
/// as a username or as a login.
#[test]
fn a_released_name_never_parses() {
    assert_eq!(
        POLICY.parse("~1234").map_err(|error| error.kind()),
        Err(ValidationErrorKind::ForbiddenChar)
    );
    for released in ["~12", "~1234"] {
        assert!(POLICY.parse(released).is_err(), "{released}");
        assert!(
            LoginIdentifier::parse(released, &POLICY).is_err(),
            "{released}"
        );
    }
    assert_eq!(POLICY.derive("~12"), None, "too short without the `~`");
    assert_eq!(
        POLICY.derive("~1234").map(|name| name.as_str().to_owned()),
        Some("1234".to_owned())
    );
}

#[test]
fn login_identifiers_pick_email_or_username_and_share_canonical_keys() {
    let parse = |input: &str| LoginIdentifier::parse(input, &POLICY).unwrap();
    assert_eq!(parse("Alice").canonical(), "alice");
    assert_eq!(parse(" ALICE ").canonical(), "alice");
    assert_eq!(parse("Alice@Example.COM").canonical(), "alice@example.com");
    assert!(matches!(parse("alice"), LoginIdentifier::Username(_)));
    assert!(matches!(parse("a@b.example"), LoginIdentifier::Email(_)));
    assert!(LoginIdentifier::parse("al", &POLICY).is_err());
    assert!(LoginIdentifier::parse("a@b", &POLICY).is_err());
    let email = NormalizedEmail::parse(" Bob@Example.com ").unwrap();
    assert_eq!(email.as_str(), "bob@example.com");
    assert_eq!(email.domain(), "example.com");
    assert_eq!(format!("{email:?}"), "NormalizedEmail(..)");
    assert_eq!(
        NormalizedEmail::parse(email.as_str()).unwrap(),
        email,
        "idempotent"
    );
}
