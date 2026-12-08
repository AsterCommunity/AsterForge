use super::*;
use crate::display::{normalize_bounded_display_text, normalize_public_asset_url};
use crate::email::{NormalizedEmail, validate_email};
use crate::email_policy::{
    EmailPolicyList, normalize_email_policy_domain, normalize_email_policy_email,
    normalize_email_policy_items, normalized_email_and_domain, parse_email_policy_item,
};
use crate::filename::{storage_path_from_blob_key, validate_name};

fn assert_log_safe(error: &ValidationError, input: &str) {
    let display = error.to_string();
    let debug = format!("{error:?}");
    for rendered in [&display, &debug] {
        assert!(
            !rendered.contains(input),
            "{rendered:?} embeds the input {input:?}"
        );
    }
    assert_eq!(display, error.message());
}

#[test]
fn kind_set_is_closed_enumerable_and_stable_on_the_wire() {
    let codes = ValidationErrorKind::ALL.map(ValidationErrorKind::as_str);
    assert_eq!(
        codes,
        [
            "empty",
            "too_short",
            "too_long",
            "control_char",
            "whitespace",
            "non_ascii",
            "forbidden_char",
            "reserved_name",
            "malformed",
        ]
    );
    for kind in ValidationErrorKind::ALL {
        let json = serde_json::to_string(&kind).unwrap();
        assert_eq!(json, format!("\"{}\"", kind.as_str()));
        assert_eq!(kind.to_string(), kind.as_str());
        assert_eq!(
            serde_json::from_str::<ValidationErrorKind>(&json).unwrap(),
            kind
        );
        // Exhaustive: a new variant must be added to `ALL` before this compiles.
        match kind {
            ValidationErrorKind::Empty
            | ValidationErrorKind::TooShort
            | ValidationErrorKind::TooLong
            | ValidationErrorKind::ControlChar
            | ValidationErrorKind::Whitespace
            | ValidationErrorKind::NonAscii
            | ValidationErrorKind::ForbiddenChar
            | ValidationErrorKind::ReservedName
            | ValidationErrorKind::Malformed => {}
        }
    }
    let unique = ValidationErrorKind::ALL
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(unique.len(), ValidationErrorKind::ALL.len());
    // Closed set: unknown or differently cased codes do not deserialize.
    for unknown in ["\"unknown\"", "\"Empty\"", "\"too-long\"", "\"\"", "3"] {
        assert!(serde_json::from_str::<ValidationErrorKind>(unknown).is_err());
    }
}

#[test]
fn accessors_expose_structure_and_input_stays_out_of_display_and_debug() {
    let error = ValidationError::new(
        ValidationErrorKind::Malformed,
        "email",
        "invalid email format",
    );
    assert_eq!(error.kind(), ValidationErrorKind::Malformed);
    assert_eq!(error.field(), "email");
    assert_eq!(error.message(), "invalid email format");
    assert_eq!(error.input(), None);
    assert_eq!(error.to_string(), "invalid email format");

    let with_input = error.clone().with_input("alice@secret.example");
    assert_eq!(with_input.input(), Some("alice@secret.example"));
    assert_eq!(with_input.to_string(), error.to_string());
    assert_log_safe(&with_input, "alice@secret.example");
    assert!(format!("{with_input:?}").contains("[REDACTED]"));
    assert_ne!(with_input, error);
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

#[test]
fn email_policy_errors_never_echo_the_domain_or_email() {
    let overlong_domain = format!("{}example", "secretlabel.".repeat(25));
    assert!(overlong_domain.len() > 253);
    let cases = [
        ("   ", ValidationErrorKind::Empty),
        ("@", ValidationErrorKind::Empty),
        (overlong_domain.as_str(), ValidationErrorKind::TooLong),
        ("用户.中国", ValidationErrorKind::NonAscii),
        ("secret.exämple", ValidationErrorKind::NonAscii),
        ("secret\t.example", ValidationErrorKind::ControlChar),
        ("localhost-secret", ValidationErrorKind::Malformed),
        (".secret.example", ValidationErrorKind::Malformed),
        ("secret.example.", ValidationErrorKind::Malformed),
        ("secret..example", ValidationErrorKind::Malformed),
        ("secret_name.example", ValidationErrorKind::Malformed),
        ("secret name.example", ValidationErrorKind::Malformed),
    ];
    for (input, kind) in cases {
        let error = normalize_email_policy_domain(input).unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
        assert_eq!(error.field(), "email policy domain");
        if !input.trim().is_empty() && input != "@" {
            assert_log_safe(&error, input.trim());
        }
        assert!(!error.to_string().contains("secret"), "{error}");
    }

    // Exact-email entries report through the email field.
    let error = parse_email_policy_item("alice@@secret.example").unwrap_err();
    assert_eq!(error.field(), "email");
    assert_eq!(error.kind(), ValidationErrorKind::Malformed);
    assert_log_safe(&error, "alice@@secret.example");
    let error = normalize_email_policy_email("bob\n@secret.example").unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::ControlChar);
    let error = normalized_email_and_domain("carol@secret").unwrap_err();
    assert_log_safe(&error, "carol@secret");
}

#[test]
fn policy_list_write_path_attaches_the_item_for_the_ui_only() {
    let error = EmailPolicyList::from_items(["ok.example", "  secret-host  ", "never.reached"])
        .unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::Malformed);
    assert_eq!(error.field(), "email policy domain");
    assert_eq!(error.input(), Some("secret-host"));
    assert_log_safe(&error, "secret-host");

    let error = normalize_email_policy_items(["alice@secret"]).unwrap_err();
    assert_eq!(error.input(), Some("alice@secret"));
    assert_log_safe(&error, "alice@secret");

    // The lossy runtime reader hands the item and a structured error to the caller separately.
    let mut seen = Vec::new();
    let list = EmailPolicyList::from_items_lossy(
        ["ok.example", "用户.中国", "secret-host"],
        |item, error| {
            assert_eq!(error.input(), None);
            assert_log_safe(error, item);
            seen.push((error.field().to_owned(), error.kind()));
        },
    );
    assert!(list.matches("a@ok.example", "ok.example"));
    assert_eq!(
        seen,
        [
            (
                "email policy domain".to_owned(),
                ValidationErrorKind::NonAscii
            ),
            (
                "email policy domain".to_owned(),
                ValidationErrorKind::Malformed
            ),
        ]
    );
}

#[test]
fn filename_errors_never_echo_the_name_or_the_offending_character() {
    for forbidden in ['/', '\\', '\0', ':', '*', '?', '"', '<', '>', '|'] {
        let input = format!("secret{forbidden}report.txt");
        let error = validate_name(&input).unwrap_err();
        assert_eq!(
            error.kind(),
            ValidationErrorKind::ForbiddenChar,
            "{input:?}"
        );
        assert_eq!(error.field(), "name");
        assert_log_safe(&error, &input);
        assert!(
            !error.to_string().contains(forbidden),
            "{error} echoes {forbidden:?}"
        );
    }
    let overlong = "秘".repeat(100);
    let cases = [
        (String::new(), ValidationErrorKind::Empty),
        (overlong, ValidationErrorKind::TooLong),
        (".".to_owned(), ValidationErrorKind::ReservedName),
        ("..".to_owned(), ValidationErrorKind::ReservedName),
        ("COM1.secret".to_owned(), ValidationErrorKind::ReservedName),
        ("nul".to_owned(), ValidationErrorKind::ReservedName),
        (
            "secret\u{1}name".to_owned(),
            ValidationErrorKind::ControlChar,
        ),
        ("secret\nname".to_owned(), ValidationErrorKind::ControlChar),
        (" secret".to_owned(), ValidationErrorKind::Malformed),
        ("secret.".to_owned(), ValidationErrorKind::Malformed),
    ];
    for (input, kind) in cases {
        let error = validate_name(&input).unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
        if input.len() > 2 {
            assert_log_safe(&error, input.trim());
        }
    }
}

#[test]
fn blob_key_errors_are_classified_without_echoing_the_key() {
    let cases = [
        ("abc", ValidationErrorKind::TooShort),
        ("秘密key", ValidationErrorKind::NonAscii),
        ("ab\u{7f}cdef", ValidationErrorKind::ControlChar),
        ("ab/cdef", ValidationErrorKind::ForbiddenChar),
        ("ab\\cdef", ValidationErrorKind::ForbiddenChar),
        ("abcd:ef", ValidationErrorKind::ForbiddenChar),
        ("..abcdef", ValidationErrorKind::ReservedName),
        ("ab..cdef", ValidationErrorKind::ReservedName),
    ];
    for (input, kind) in cases {
        let error = storage_path_from_blob_key(input).unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
        assert_eq!(error.field(), "blob key");
        assert_log_safe(&error, input);
    }
}

#[test]
fn display_helpers_report_only_the_field_label_and_limit() {
    let secret = "secret-title-text";
    let error = normalize_bounded_display_text("branding_title", secret, 4).unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::TooLong);
    assert_eq!(error.field(), "branding_title");
    assert_eq!(error.to_string(), "branding_title exceeds 4 bytes");
    assert_log_safe(&error, secret);

    let error = normalize_bounded_display_text("branding_title", "sec\u{7}ret", 64).unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::ControlChar);
    assert_log_safe(&error, "sec\u{7}ret");

    for (input, kind) in [
        ("/secret path.svg", ValidationErrorKind::Whitespace),
        ("javascript:secret()", ValidationErrorKind::Malformed),
        (
            "ftp://secret.example/icon.svg",
            ValidationErrorKind::Malformed,
        ),
    ] {
        let error = normalize_public_asset_url("branding_favicon_url", input, 512).unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
        assert_eq!(error.field(), "branding_favicon_url");
        assert_log_safe(&error, input);
    }
    let long = format!("/{}", "secret".repeat(2000));
    let error = normalize_public_asset_url("branding_favicon_url", &long, 512).unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::TooLong);
    assert_eq!(error.to_string(), "branding_favicon_url exceeds 512 bytes");
}

mod usernames {
    use crate::ValidationErrorKind;
    use crate::email::NormalizedEmail;
    use crate::login::LoginIdentifier;
    use crate::username::UsernamePolicy;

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
                .map(super::super::username::Username::into_string)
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
                .map(super::super::username::Username::into_string)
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
}

/// `NormalizedEmail` against the specification frozen in AsterForge#157. The table rows are the
/// issue's example table; every other test here covers a boundary of one pipeline step.
mod normalized_emails {
    use crate::ValidationErrorKind::{self, ControlChar, ForbiddenChar, Malformed, TooLong};
    use crate::email::{NormalizedEmail, ascii_domain};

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
            super::assert_log_safe(&error, input);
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
}

/// [`MAX_INPUT_BYTES`]: what is refused without being read, and what it leaves room for.
mod input_limit {
    use crate::email::{DOMAIN_MAPPINGS, NormalizedEmail, ascii_domain, validate_email};
    use crate::login::LoginIdentifier;
    use crate::username::UsernamePolicy;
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

    /// The length decides before the content: control characters, which every parser looks for
    /// first, are not found in oversized input, and no domain is mapped.
    #[test]
    fn oversized_input_is_not_read() {
        let oversized = format!("\n@{}", "b\u{FC}cher.".repeat(MAX_INPUT_BYTES));
        let before = DOMAIN_MAPPINGS.get();
        for result in [
            kind(NormalizedEmail::parse(&oversized)),
            kind(LoginIdentifier::parse(&oversized, &USERNAMES)),
            kind(USERNAMES.parse(&oversized)),
            kind(validate_email(&oversized)),
        ] {
            assert_eq!(
                result.map(|(kind, _)| kind),
                Some(ValidationErrorKind::TooLong)
            );
        }
        assert_eq!(DOMAIN_MAPPINGS.get(), before, "no domain was mapped");
        NormalizedEmail::parse("alice@example.com").unwrap();
        assert_eq!(DOMAIN_MAPPINGS.get(), before + 1, "the counter counts");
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
}
