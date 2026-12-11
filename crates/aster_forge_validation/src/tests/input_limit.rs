//! `MAX_INPUT_BYTES`: what is refused without being read, and what it leaves room for.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use crate::email::{NormalizedEmail, ascii_domain, validate_email};
use crate::identity::login::LoginIdentifier;
use crate::identity::username::UsernamePolicy;
use crate::{MAX_INPUT_BYTES, Result, ValidationErrorKind};

const USERNAMES: UsernamePolicy = UsernamePolicy::ASCII_4_TO_16;

fn kind<T>(result: Result<T>) -> Option<(ValidationErrorKind, String)> {
    result
        .err()
        .map(|error| (error.kind(), error.field().to_owned()))
}

/// `value` with leading spaces, `length` bytes in all.
fn padded(value: &str, length: usize) -> String {
    format!("{}{value}", " ".repeat(length - value.len()))
}

#[test]
fn the_limit_is_inclusive_for_every_parser() {
    let email = |length| padded("alice@example.com", length);
    let username = |length| padded("alice", length);
    let refused = |field: &str| Some((ValidationErrorKind::TooLong, field.to_owned()));
    let (at, over) = (MAX_INPUT_BYTES, MAX_INPUT_BYTES + 1);
    assert_eq!(kind(NormalizedEmail::parse(&email(at))), None);
    assert_eq!(kind(NormalizedEmail::parse(&email(over))), refused("email"));
    assert_eq!(kind(USERNAMES.parse(&username(at))), None);
    assert_eq!(kind(USERNAMES.parse(&username(over))), refused("username"));
    assert_eq!(kind(ascii_domain(&padded("example.com", at))), None);
    assert_eq!(
        kind(ascii_domain(&padded("example.com", over))),
        refused("domain")
    );
    for input in [email, username] {
        assert_eq!(kind(LoginIdentifier::parse(&input(at), &USERNAMES)), None);
        assert_eq!(
            kind(LoginIdentifier::parse(&input(over), &USERNAMES)),
            refused("identifier")
        );
    }
    assert!(USERNAMES.derive(&username(at)).is_some());
    assert!(USERNAMES.derive(&username(over)).is_none());
}

/// The length decides before the content. Every parser refuses these inputs for another reason
/// once it reads them: the control character is found by the first scan, the broken punycode label
/// only by mapping the domain.
#[test]
fn oversized_input_is_not_read() {
    let label = "xn--\u{FC}.";
    for (short, refused) in [
        (
            "\n@example.com".to_owned(),
            ValidationErrorKind::ControlChar,
        ),
        (format!("a@{label}com"), ValidationErrorKind::Malformed),
    ] {
        assert_eq!(
            kind(NormalizedEmail::parse(&short)),
            Some((refused, "email".to_owned())),
            "read: {short:?}"
        );
        let oversized = format!("{short}.{}", label.repeat(MAX_INPUT_BYTES));
        for result in [
            kind(NormalizedEmail::parse(&oversized)),
            kind(LoginIdentifier::parse(&oversized, &USERNAMES)),
            kind(USERNAMES.parse(&oversized)),
            kind(ascii_domain(&oversized)),
            kind(validate_email(&oversized)),
        ] {
            assert_eq!(
                result.map(|(kind, _)| kind),
                Some(ValidationErrorKind::TooLong),
                "not read: {short:?}"
            );
        }
    }
}

/// `text` in 4-byte mathematical letters and digits, the longest spelling of ASCII ones.
fn mathematical(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'a'..='z' => char::from_u32(0x1D41A + u32::from(c) - u32::from('a')).unwrap(),
            '0'..='9' => char::from_u32(0x1D7CE + u32::from(c) - u32::from('0')).unwrap(),
            other => other,
        })
        .collect()
}

#[test]
fn long_spellings_of_a_full_length_address_are_accepted() {
    // A 254-byte address whose domain is written in 4-byte letters.
    let labels = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(57),
    ];
    let domain = labels.join(".");
    let submitted = format!("me@{}", mathematical(&domain));
    assert!(submitted.len() > 900, "{}", submitted.len());
    let parsed = NormalizedEmail::parse(&submitted).unwrap();
    assert_eq!(parsed.as_str(), format!("me@{domain}"));
    assert_eq!(parsed.as_str().len(), 252);

    // A domain of 253 ASCII bytes in punycode, itself written in 4-byte letters.
    let unicode = vec!["\u{52F}"; 31].join(".");
    let ascii = ascii_domain(&unicode).unwrap();
    assert!((200..=253).contains(&ascii.len()), "{}", ascii.len());
    let submitted = format!("{}@{}", "e\u{301}".repeat(32), mathematical(&ascii));
    assert!(submitted.len() <= MAX_INPUT_BYTES);
    let parsed = NormalizedEmail::parse(&submitted).unwrap();
    assert_eq!(
        parsed.as_str(),
        format!("{}@{unicode}", "\u{E9}".repeat(32))
    );
}
