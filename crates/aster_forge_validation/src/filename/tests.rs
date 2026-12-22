use super::*;

#[test]
fn validate_name_accepts_and_rejects_expected_values() {
    assert!(validate_name("hello.txt").is_ok());
    assert!(validate_name(".gitignore").is_ok());
    assert!(validate_name("file (1).txt").is_ok());
    assert!(validate_name("cafe\u{0301}.txt").is_ok());

    assert!(validate_name("").is_err());
    assert!(validate_name("a/b").is_err());
    assert!(validate_name("a\\b").is_err());
    assert!(validate_name("a:b").is_err());
    assert!(validate_name("a*b").is_err());
    assert!(validate_name("a?b").is_err());
    assert!(validate_name("a\"b").is_err());
    assert!(validate_name("a<b").is_err());
    assert!(validate_name("a>b").is_err());
    assert!(validate_name("a|b").is_err());
    assert!(validate_name(".").is_err());
    assert!(validate_name("..").is_err());
    assert!(validate_name("a\x01b").is_err());
    assert!(validate_name("a\nb").is_err());
    assert!(validate_name("a\tb").is_err());
    assert!(validate_name(" leading").is_err());
    assert!(validate_name("trailing ").is_err());
    assert!(validate_name("ends.").is_err());

    assert!(validate_name(&"a".repeat(256)).is_err());
    assert!(validate_name(&"a".repeat(255)).is_ok());
}

/// Bidi controls and other `Cf` format characters can visually disguise an extension (`exe` shown
/// reversed); names reject them like the email parser does.
#[test]
fn validate_name_rejects_format_and_bidi_control_characters() {
    for c in [
        '\u{202A}',
        '\u{202B}',
        '\u{202C}',
        '\u{202D}',
        '\u{202E}',
        '\u{2066}',
        '\u{2067}',
        '\u{2068}',
        '\u{2069}',
        '\u{200B}',
        '\u{200D}',
        '\u{2060}',
        '\u{FEFF}',
        '\u{AD}',
        '\u{61C}',
        '\u{E0001}',
    ] {
        for name in [
            format!("evil{c}exe.txt"),
            format!("{c}name.txt"),
            format!("name{c}.txt"),
        ] {
            let error = validate_name(&name).unwrap_err();
            assert_eq!(error.kind(), ValidationErrorKind::ForbiddenChar, "{name:?}");
            assert_eq!(error.field(), "name");
            assert_log_safe(&error, &name);
            assert!(
                validate_normalized_name(&name).is_err(),
                "{name:?} is rejected after normalization too"
            );
        }
    }
}

#[test]
fn normalize_validate_name_normalizes_nfd_to_nfc() {
    let normalized = normalize_validate_name("cafe\u{0301}.txt").unwrap();
    assert_eq!(normalized, "caf\u{00e9}.txt");
}

/// `(name, NFC)`, through the crate's one normalizer (#513). Stored names depend on these: a
/// changed vector is a different normalization of names already stored.
const PINNED_NFC: &[(&str, &str)] = &[
    // Decomposed: e U+0301 composes.
    ("cafe\u{301}.txt", "caf\u{e9}.txt"),
    // Already NFC: unchanged.
    ("r\u{e9}sum\u{e9}.pdf", "r\u{e9}sum\u{e9}.pdf"),
    // Singleton: ANGSTROM SIGN is canonically \u{c5}.
    ("\u{212b}ngstr\u{f6}m", "\u{c5}ngstr\u{f6}m"),
    // Canonical ordering: dot below (ccc 220) moves before the circumflex (230), then composes.
    ("a\u{302}\u{323}", "\u{1ead}"),
    // Hangul jamo compose into a syllable.
    ("\u{1100}\u{1161}\u{11a8}.md", "\u{ac01}.md"),
    // A composition exclusion stays decomposed, and its precomposed form decomposes.
    ("\u{915}\u{93c}", "\u{915}\u{93c}"),
    ("\u{958}", "\u{915}\u{93c}"),
    // A CJK compatibility ideograph is canonically its unified ideograph.
    ("\u{f900}", "\u{8c48}"),
    // Compatibility characters are not folded (NFC, not NFKC): fullwidth A and the fi ligature.
    ("\u{ff21}\u{fb01}", "\u{ff21}\u{fb01}"),
];

#[test]
fn file_names_compose_as_pinned() {
    for (name, expected) in PINNED_NFC {
        assert_eq!(normalize_name(name), *expected, "{name:?}");
        assert_eq!(
            normalize_name(expected),
            *expected,
            "{expected:?} is stable"
        );
    }
}

#[test]
fn validate_name_rejects_windows_reserved_names() {
    for name in [
        "CON", "con", "PRN.txt", "aux", "NUL.log", "COM1", "com9.txt", "LPT1", "lpt9.prn",
    ] {
        assert!(validate_name(name).is_err(), "{name} should be rejected");
    }

    assert!(validate_name("console.txt").is_ok());
    assert!(validate_name("LPT10.txt").is_ok());
}

#[test]
fn next_copy_name_matches_platform_copy_pattern() {
    assert_eq!(next_copy_name("test.txt"), "test (1).txt");
    assert_eq!(next_copy_name("test (1).txt"), "test (2).txt");
    assert_eq!(next_copy_name("test (99).txt"), "test (100).txt");
    assert_eq!(next_copy_name("folder"), "folder (1)");
    assert_eq!(next_copy_name("folder (3)"), "folder (4)");
    assert_eq!(next_copy_name("my.file.tar.gz"), "my.file.tar (1).gz");
    assert_eq!(next_copy_name("photo (1).jpg"), "photo (2).jpg");
    assert_eq!(next_copy_name(".hidden"), ".hidden (1)");
}

/// A numeric copy suffix is a base-10 `u32`: leading zeros are canonicalized away, so `(007)` is
/// copy 7 and the next name is `(8)`.
#[test]
fn next_copy_name_parses_copy_numbers_as_decimal_integers() {
    assert_eq!(next_copy_name("file (007).txt"), "file (8).txt");
    assert_eq!(next_copy_name("file (000).txt"), "file (1).txt");
    assert_eq!(copy_name_template("file (007)").next_copy_number, 8);
    // A non-decimal suffix is not a copy number: the whole stem starts a fresh layer.
    assert_eq!(next_copy_name("file (7a).txt"), "file (7a) (1).txt");
    assert_eq!(next_copy_name("file (-7).txt"), "file (-7) (1).txt");
}

#[test]
fn next_copy_name_keeps_result_within_filename_limit() {
    let candidate = next_copy_name(&"a".repeat(MAX_FILENAME_LEN));
    assert!(candidate.ends_with(" (1)"));
    assert!(candidate.len() <= MAX_FILENAME_LEN);
    assert!(validate_name(&candidate).is_ok());

    let candidate = next_copy_name(&format!("{}.txt", "a".repeat(MAX_FILENAME_LEN - 4)));
    assert!(candidate.ends_with(" (1).txt"));
    assert!(candidate.len() <= MAX_FILENAME_LEN);
    assert!(validate_name(&candidate).is_ok());
}

#[test]
fn next_copy_name_truncates_on_utf8_boundary() {
    let candidate = next_copy_name(&format!("{}.txt", "猫".repeat(90)));
    assert!(candidate.ends_with(" (1).txt"));
    assert!(candidate.len() <= MAX_FILENAME_LEN);
    assert!(candidate.is_char_boundary(candidate.len()));
    assert!(validate_name(&candidate).is_ok());
}

#[test]
fn format_copy_name_handles_tiny_limits_and_bad_extensions() {
    let template = CopyNameTemplate {
        base_name: "abcdef".to_string(),
        ext: Some(".txt".to_string()),
        next_copy_number: 1,
    };

    assert_eq!(format_copy_name_with_limit(&template, 1, 4), " (1)");
    assert_eq!(format_copy_name_with_limit(&template, 1, 8), "abcd (1)");

    let template = CopyNameTemplate {
        base_name: String::new(),
        ext: Some(". ".to_string()),
        next_copy_number: 1,
    };
    assert_eq!(format_copy_name_with_limit(&template, 1, 12), "copy (1)");
}

#[test]
fn utf8_prefix_handles_zero_and_multibyte_boundaries() {
    assert_eq!(utf8_prefix("abc", 0), "");
    assert_eq!(utf8_prefix("abc", 5), "abc");
    assert_eq!(utf8_prefix("猫猫", 1), "");
    assert_eq!(utf8_prefix("猫猫", 3), "猫");
    assert_eq!(utf8_prefix("猫猫", 4), "猫");
}

#[test]
fn copy_name_template_parses_existing_suffix() {
    let template = copy_name_template("photo (41).jpg");
    assert_eq!(template.base_name, "photo");
    assert_eq!(template.ext.as_deref(), Some(".jpg"));
    assert_eq!(template.next_copy_number, 42);
    assert_eq!(
        format_copy_name(&template, template.next_copy_number),
        "photo (42).jpg"
    );
}

#[test]
fn copy_name_template_starts_fresh_layer_when_copy_number_space_is_exhausted() {
    // u32::MAX + 1 must not panic (debug) or wrap to 0 (release). It also must not
    // fall back to "file (1)", which almost certainly exists; the whole stem is kept
    // and a fresh copy layer starts on top of it.
    let template = copy_name_template("file (4294967295).txt");
    assert_eq!(template.base_name, "file (4294967295)");
    assert_eq!(template.next_copy_number, 1);
    assert_eq!(
        next_copy_name("file (4294967295).txt"),
        "file (4294967295) (1).txt"
    );

    // The boundary just below still increments normally.
    let template = copy_name_template("file (4294967294).txt");
    assert_eq!(template.base_name, "file");
    assert_eq!(template.next_copy_number, u32::MAX);
    assert_eq!(
        next_copy_name("file (4294967294).txt"),
        "file (4294967295).txt"
    );
}

#[test]
fn storage_path_rejects_parent_shards_and_windows_prefixes() {
    for key in ["....payload", "..abpayload", "ab..payload", "C:abpayload"] {
        assert!(storage_path_from_blob_key(key).is_err(), "{key}");
    }
    assert_eq!(storage_path_from_blob_key("a.b.c").unwrap(), "a./b./a.b.c");
}

#[test]
fn storage_path_from_blob_key_uses_two_level_sharding() {
    let hash = "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890";
    assert_eq!(
        storage_path_from_blob_key(hash).unwrap(),
        format!("ab/cd/{hash}")
    );
}

#[test]
fn storage_path_from_blob_key_rejects_values_that_cannot_be_safely_sharded() {
    assert!(storage_path_from_blob_key("abc").is_err());
    assert!(storage_path_from_blob_key("ab/cd").is_err());
    assert!(storage_path_from_blob_key("ab\\cd").is_err());
    assert!(storage_path_from_blob_key("猫猫猫猫").is_err());
}

use crate::tests::assert_log_safe;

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
fn storage_path_errors_name_the_first_rule_broken() {
    let cases = [
        ("abc", ValidationErrorKind::TooShort),
        ("", ValidationErrorKind::TooShort),
        // Four bytes, but the third and fourth are one character.
        ("abé", ValidationErrorKind::NonAscii),
        ("éabc", ValidationErrorKind::NonAscii),
        ("ab\u{1}d", ValidationErrorKind::ControlChar),
        ("ab/d", ValidationErrorKind::ForbiddenChar),
        ("abc:", ValidationErrorKind::ForbiddenChar),
        ("..cd", ValidationErrorKind::ReservedName),
        ("ab..", ValidationErrorKind::ReservedName),
    ];
    for (input, kind) in cases {
        let error = storage_path_from_blob_key(input).unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
    }
}
