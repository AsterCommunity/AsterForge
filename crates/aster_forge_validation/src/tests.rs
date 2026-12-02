use super::*;
use crate::display::{normalize_bounded_display_text, normalize_public_asset_url};
use crate::email::{email_domain, normalize_email, validate_email};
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
    let error = normalize_email(&overlong).unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::TooLong);
    assert_log_safe(&error, &overlong);
    assert_log_safe(&error, &long_local);

    let error = email_domain("not-an-email").unwrap_err();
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

mod normalized_emails {
    use crate::ValidationErrorKind;
    use crate::email::{NormalizedEmail, ascii_domain};

    #[test]
    fn invisible_and_control_characters_are_rejected() {
        for (input, kind) in [
            (
                "ali\u{200b}ce@example.com",
                ValidationErrorKind::ForbiddenChar,
            ),
            (
                "\u{feff}alice@example.com",
                ValidationErrorKind::ForbiddenChar,
            ),
            (
                "alice\u{ad}@example.com",
                ValidationErrorKind::ForbiddenChar,
            ),
            (
                "alice@exa\u{2060}mple.com",
                ValidationErrorKind::ForbiddenChar,
            ),
            ("alice\u{0}@example.com", ValidationErrorKind::ControlChar),
            ("\talice@example.com", ValidationErrorKind::ControlChar),
        ] {
            assert_eq!(
                NormalizedEmail::parse(input).map_err(|error| error.kind()),
                Err(kind),
                "{input:?}"
            );
        }
    }

    #[test]
    fn composed_and_decomposed_spellings_are_one_address() {
        let composed = NormalizedEmail::parse("\u{e1}lice@example.com").unwrap();
        let decomposed = NormalizedEmail::parse("a\u{301}lice@example.com").unwrap();
        assert_eq!(composed, decomposed);
        assert_eq!(composed.as_str(), "\u{e1}lice@example.com");
        assert_ne!(
            composed,
            NormalizedEmail::parse("alice@example.com").unwrap()
        );
    }

    /// Lowercasing can make a sequence composable: `J` + caron has no
    /// precomposed form, `j` + caron does. Parsing is still idempotent.
    #[test]
    fn parsing_is_idempotent_when_lowercasing_makes_a_sequence_composable() {
        let once = NormalizedEmail::parse("J\u{30C}@example.com").unwrap();
        assert_eq!(once.as_str(), "\u{1F0}@example.com");
        assert_eq!(NormalizedEmail::parse(once.as_str()).unwrap(), once);
        assert_eq!(
            NormalizedEmail::parse("j\u{30C}@example.com").unwrap(),
            once
        );
    }

    #[test]
    fn domains_compare_in_their_ascii_form() {
        let unicode = NormalizedEmail::parse("a@b\u{fc}cher.example").unwrap();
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
