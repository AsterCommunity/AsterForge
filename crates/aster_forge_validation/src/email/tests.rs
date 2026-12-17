//! `NormalizedEmail` against the specification frozen in AsterForge#157 (the table rows are the
//! issue's example table; every other test covers a boundary of one pipeline step), and email
//! errors that never echo the address.

use crate::ValidationErrorKind::{self, ControlChar, ForbiddenChar, Malformed, TooLong};
use crate::email::validate_email;
use crate::email::{NormalizedEmail, ascii_domain};
use crate::tests::assert_log_safe;

fn parse(input: &str) -> Result<String, ValidationErrorKind> {
    NormalizedEmail::parse(input)
        .map(NormalizedEmail::into_string)
        .map_err(|error| error.kind())
}

/// The example table of AsterForge#157, row for row.
const SPEC: &[(&str, Result<&str, ValidationErrorKind>)] = &[
    ("  Alice@Example.COM ", Ok("alice@example.com")),
    ("\u{C9}@x.com", Ok("\u{C9}@x.com")),
    ("E\u{301}@x.com", Ok("\u{C9}@x.com")),
    ("\u{E9}@x.com", Ok("\u{E9}@x.com")),
    ("e\u{301}@x.com", Ok("\u{E9}@x.com")),
    ("J\u{30C}@x.com", Ok("\u{1F0}@x.com")),
    ("\u{E9}l\u{E8}ve@x.com", Ok("\u{E9}l\u{E8}ve@x.com")),
    ("\u{5F20}\u{4E09}@x.com", Ok("\u{5F20}\u{4E09}@x.com")),
    ("\u{130}@x.com", Ok("\u{130}@x.com")),
    ("user@B\u{DC}CHER.de", Ok("user@b\u{FC}cher.de")),
    ("user@xn--bcher-kva.de", Ok("user@b\u{FC}cher.de")),
    (
        "user@\u{FF25}\u{FF38}\u{FF21}\u{FF2D}\u{FF30}\u{FF2C}\u{FF25}.com",
        Ok("user@example.com"),
    ),
    ("user+tag@x.com", Ok("user+tag@x.com")),
    ("First.Last@Gmail.com", Ok("first.last@gmail.com")),
    ("\u{FF41}lice@x.com", Err(ForbiddenChar)),
    ("\u{FB01}nance@x.com", Err(ForbiddenChar)),
    ("a\u{B2}@x.com", Err(ForbiddenChar)),
    ("\u{24D0}lice@x.com", Err(ForbiddenChar)),
    ("alice\u{200B}@x.com", Err(ForbiddenChar)),
    ("alice@x.com\n", Err(ControlChar)),
];

#[test]
fn the_frozen_specification_table_holds() {
    for (input, expected) in SPEC {
        assert_eq!(parse(input), expected.map(str::to_owned), "{input:?}");
    }
}

#[test]
fn every_normalized_value_parses_back_unchanged() {
    for (input, expected) in SPEC {
        if let Ok(normalized) = expected {
            assert_eq!(parse(normalized).as_deref(), Ok(*normalized), "{input:?}");
        }
    }
}

#[test]
fn spellings_that_look_identical_are_one_address() {
    for (left, right) in [
        ("\u{C9}@x.com", "E\u{301}@x.com"),
        ("\u{E9}@x.com", "e\u{301}@x.com"),
        ("\u{1F0}@x.com", "j\u{30C}@x.com"),
        ("Alice@Example.com", "alice@example.com"),
        ("a@B\u{DC}CHER.de", "a@xn--bcher-kva.de"),
        ("a@example\u{3002}com", "a@example.com"),
    ] {
        assert_eq!(parse(left), parse(right), "{left:?} vs {right:?}");
        assert!(parse(left).is_ok(), "{left:?}");
    }
}

#[test]
fn non_ascii_case_and_provider_conventions_keep_addresses_apart() {
    for (left, right) in [
        ("\u{E9}@x.com", "\u{C9}@x.com"),
        ("\u{130}@x.com", "i@x.com"),
        ("alice+tag@x.com", "alice@x.com"),
        ("a.lice@gmail.com", "alice@gmail.com"),
    ] {
        assert_ne!(parse(left), parse(right), "{left:?} vs {right:?}");
    }
}

#[test]
fn every_control_character_class_is_rejected_before_trimming() {
    for input in [
        "\talice@x.com",
        "alice@x.com\n",
        "alice@x.com\r\n",
        "al\u{0}ice@x.com",
        "alice\u{7F}@x.com",
        "alice\u{85}@x.com",
        "alice@x\u{1B}.com",
    ] {
        assert_eq!(parse(input), Err(ControlChar), "{input:?}");
    }
}

/// Category Cf characters from several blocks, in the local part and the domain, including
/// ones a hand-written list easily misses.
#[test]
fn every_format_character_is_rejected_anywhere() {
    for c in [
        '\u{AD}',
        '\u{600}',
        '\u{61C}',
        '\u{180E}',
        '\u{200B}',
        '\u{200D}',
        '\u{200E}',
        '\u{202E}',
        '\u{2060}',
        '\u{2066}',
        '\u{FEFF}',
        '\u{FFF9}',
        '\u{110BD}',
        '\u{1D173}',
        '\u{E0001}',
        '\u{E007F}',
    ] {
        for input in [format!("ali{c}ce@x.com"), format!("alice@ex{c}ample.com")] {
            assert_eq!(parse(&input), Err(ForbiddenChar), "{input:?}");
        }
    }
}

/// Punycode can encode characters the raw input may not contain. A domain that decodes to a
/// format character (here a Sinhala name with a ZWJ) is rejected, so no stored value fails
/// to parse back.
#[test]
fn punycode_domains_decoding_to_format_characters_are_rejected() {
    assert_eq!(parse("user@xn--10cl1a0b660p.com"), Err(ForbiddenChar));
    assert_eq!(
        parse("user@\u{DC1}\u{DCA}\u{200D}\u{DBB}\u{DD3}.com"),
        Err(ForbiddenChar),
        "the same domain submitted in Unicode"
    );
    assert_eq!(
        parse("user@xn--bcher-kva.de").as_deref(),
        Ok("user@b\u{FC}cher.de")
    );
}

/// Only the local part is checked for compatibility characters; the domain maps them.
#[test]
fn compatibility_characters_are_rejected_in_the_local_part_only() {
    for local in [
        "\u{FF41}", "\u{FB01}", "\u{B2}", "\u{24D0}", "\u{2160}", "\u{3164}",
    ] {
        assert_eq!(
            parse(&format!("{local}x@x.com")),
            Err(ForbiddenChar),
            "{local:?}"
        );
    }
    assert_eq!(
        parse("a@\u{FF58}.com").as_deref(),
        Ok("a@x.com"),
        "fullwidth domain letters are mapped, not rejected"
    );
}

#[test]
fn structure_is_checked_after_normalization() {
    for (input, kind) in [
        ("alice", Malformed),
        ("", Malformed),
        ("   ", Malformed),
        ("@x.com", Malformed),
        ("alice@", Malformed),
        ("a@b@x.com", Malformed),
        ("alice@localhost", Malformed),
        ("alice@xn--zz.com", Malformed),
        ("alice@example.com.", Malformed),
        ("alice@example.com\u{3002}", Malformed),
        ("alice@.example.com", Malformed),
        ("alice@example..com", Malformed),
        ("alice@.", Malformed),
    ] {
        assert_eq!(parse(input), Err(kind), "{input:?}");
    }
}

/// The 254-byte limit applies to the normalized value, not to what was submitted.
#[test]
fn the_length_limit_counts_normalized_bytes() {
    let domain = "@example.com";
    let at_limit = format!("{}{domain}", "a".repeat(254 - domain.len()));
    assert_eq!(at_limit.len(), 254);
    assert_eq!(parse(&at_limit).as_deref(), Ok(at_limit.as_str()));
    let over = format!("{}{domain}", "a".repeat(255 - domain.len()));
    assert_eq!(parse(&over), Err(TooLong));
    assert_eq!(
        parse(&format!("   {at_limit}   ")).as_deref(),
        Ok(at_limit.as_str()),
        "surrounding whitespace does not count"
    );
    let shrinking = format!("e\u{301}{}{domain}", "a".repeat(254 - domain.len() - 2));
    assert_eq!(shrinking.len(), 255);
    assert_eq!(parse(&shrinking).map(|value| value.len()), Ok(254));
}

#[test]
fn errors_and_debug_never_echo_the_address() {
    for input in [
        "s\u{FF45}cret@x.com",
        "se\u{200B}cret@x.com",
        "secret@xn--zz.com",
    ] {
        let error = NormalizedEmail::parse(input).unwrap_err();
        assert_log_safe(&error, input);
        assert!(!error.to_string().contains("cret"), "{input:?}");
    }
    let email = NormalizedEmail::parse("secret@x.com").unwrap();
    assert_eq!(format!("{email:?}"), "NormalizedEmail(..)");
}

#[test]
fn domains_compare_in_their_ascii_form() {
    let unicode = NormalizedEmail::parse("a@b\u{fc}cher.example").unwrap();
    assert_eq!(unicode.domain(), "b\u{fc}cher.example");
    assert_eq!(unicode.ascii_domain().unwrap(), "xn--bcher-kva.example");
    assert_eq!(
        ascii_domain("XN--BCHER-KVA.example").unwrap(),
        "xn--bcher-kva.example"
    );
    assert_eq!(
        ascii_domain("B\u{fc}cher.Example").unwrap(),
        "xn--bcher-kva.example"
    );
    assert!(ascii_domain("").is_err());
}

#[test]
fn email_errors_never_echo_the_address() {
    let long_local = "secret".repeat(50);
    let cases = [
        ("alice\n@secret.example", ValidationErrorKind::ControlChar),
        (
            "alice@secret.example\u{85}",
            ValidationErrorKind::ControlChar,
        ),
        ("alice@@secret.example", ValidationErrorKind::Malformed),
        ("alice@secret@example", ValidationErrorKind::Malformed),
        ("alice.secret.example", ValidationErrorKind::Malformed),
        ("@secret.example", ValidationErrorKind::Malformed),
        ("alice@secretdomain", ValidationErrorKind::Malformed),
        ("用户@例子", ValidationErrorKind::Malformed),
    ];
    for (input, kind) in cases {
        let error = validate_email(input).unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
        assert_eq!(error.field(), "email");
        assert_log_safe(&error, input);
    }
    let overlong = format!("{long_local}@secret.example");
    let error = NormalizedEmail::parse(&overlong).unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::TooLong);
    assert_log_safe(&error, &overlong);
    assert_log_safe(&error, &long_local);

    let error = NormalizedEmail::parse("not-an-email").unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::Malformed);
    assert_log_safe(&error, "not-an-email");
}

/// Each structure rule has a message of its own, all of kind `Malformed`, and none holds the
/// address. `validate_email` and `NormalizedEmail::parse` give the same one.
#[test]
fn each_structure_rule_names_itself() {
    for (input, rule) in [
        ("distinctive.example", "email must contain exactly one @"),
        (
            "distinctive@distinctive@x.example",
            "email must contain exactly one @",
        ),
        ("@distinctive.example", "email local part is empty"),
        ("distinctive@", "email domain is empty"),
        ("distinctive@localhost", "email domain must contain a dot"),
        ("distinctive@x.example.", "email domain has an empty label"),
        ("distinctive@.x.example", "email domain has an empty label"),
        ("distinctive@x..example", "email domain has an empty label"),
    ] {
        for error in [
            validate_email(input).unwrap_err(),
            NormalizedEmail::parse(input).unwrap_err(),
        ] {
            assert_eq!(
                (error.kind(), error.message()),
                (Malformed, rule),
                "{input}"
            );
            assert_eq!(error.input(), None, "{input}");
            assert_log_safe(&error, input);
            assert_log_safe(&error, "distinctive");
        }
    }
    let error = NormalizedEmail::parse("distinctive@xn--zz.example").unwrap_err();
    assert_eq!(
        (error.kind(), error.message()),
        (Malformed, "email domain is not a valid domain name"),
        "only the parse maps the domain"
    );
    assert_log_safe(&error, "distinctive");
}
