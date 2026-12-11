#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use super::{REVERSE_DNS_MAX_LEN, REVERSE_DNS_MAX_SEGMENT_LEN, ReverseDns, ReverseDnsError};

const FORGE: ReverseDns = ReverseDns::new("com.astercosm.forge");

fn rejected(value: &str) -> ReverseDnsError {
    ReverseDns::parse(value).expect_err(value)
}

fn segment(byte: char, len: usize) -> String {
    std::iter::repeat_n(byte, len).collect()
}

#[test]
fn valid_identifiers_parse_and_keep_their_text() {
    for value in [
        "a.b",
        "com.astercosm.forge.audit",
        "io.x-y_z.v2",
        "a1.b2",
        "a_.b",
        "a.b_",
        "com.example.a-1",
    ] {
        let parsed = ReverseDns::parse(value).expect(value);
        assert_eq!(parsed.as_str(), value);
        assert_eq!(parsed.to_string(), value);
    }
}

#[test]
fn one_segment_is_too_few_and_two_are_enough() {
    assert_eq!(rejected("com"), ReverseDnsError::TooFewSegments);
    assert_eq!(rejected("a"), ReverseDnsError::TooFewSegments);
    assert!(ReverseDns::parse("com.x").is_ok());
}

#[test]
fn empty_segments_are_rejected_by_position() {
    assert_eq!(rejected(""), ReverseDnsError::EmptySegment { segment: 1 });
    assert_eq!(rejected("."), ReverseDnsError::EmptySegment { segment: 1 });
    assert_eq!(
        rejected(".com.x"),
        ReverseDnsError::EmptySegment { segment: 1 }
    );
    assert_eq!(
        rejected("com..x"),
        ReverseDnsError::EmptySegment { segment: 2 }
    );
    assert_eq!(
        rejected("com.x."),
        ReverseDnsError::EmptySegment { segment: 3 }
    );
    assert_eq!(rejected("a."), ReverseDnsError::EmptySegment { segment: 2 });
    assert_eq!(rejected(".."), ReverseDnsError::EmptySegment { segment: 1 });
}

#[test]
fn a_segment_starts_with_a_lowercase_letter() {
    for (value, position) in [
        ("Com.x", 1),
        ("1com.x", 1),
        ("_com.x", 1),
        ("-com.x", 1),
        ("com.9x", 2),
        ("com._x", 2),
        ("com.-x", 2),
        ("com.x.Y", 3),
        ("com.\u{e9}t\u{e9}", 2),
    ] {
        assert_eq!(
            rejected(value),
            ReverseDnsError::InvalidSegmentStart { segment: position },
            "{value:?}"
        );
    }
}

#[test]
fn a_segment_contains_only_lowercase_letters_digits_underscore_and_hyphen() {
    for (value, position) in [
        ("com.aB", 2),
        ("com.a b", 2),
        ("com.a/b", 2),
        ("com.a:b", 2),
        ("com.a\u{e9}", 2),
        ("com.a\0", 2),
        ("cOm.x", 1),
        ("com.x.a+b", 3),
    ] {
        assert_eq!(
            rejected(value),
            ReverseDnsError::InvalidCharacter { segment: position },
            "{value:?}"
        );
    }
}

#[test]
fn a_segment_does_not_end_with_a_hyphen() {
    assert_eq!(
        rejected("com.a-"),
        ReverseDnsError::TrailingHyphen { segment: 2 }
    );
    assert_eq!(
        rejected("a-.b"),
        ReverseDnsError::TrailingHyphen { segment: 1 }
    );
    assert!(ReverseDns::parse("a-b.c").is_ok());
}

#[test]
fn segment_length_is_checked_at_the_limit_and_one_over() {
    let at_limit = format!("com.{}", segment('a', REVERSE_DNS_MAX_SEGMENT_LEN));
    assert!(ReverseDns::parse(&at_limit).is_ok());
    let over = format!("com.{}", segment('a', REVERSE_DNS_MAX_SEGMENT_LEN + 1));
    assert_eq!(
        rejected(&over),
        ReverseDnsError::SegmentTooLong { segment: 2 }
    );
    let first_over = format!("{}.x", segment('a', REVERSE_DNS_MAX_SEGMENT_LEN + 1));
    assert_eq!(
        rejected(&first_over),
        ReverseDnsError::SegmentTooLong { segment: 1 }
    );
}

#[test]
fn total_length_is_checked_at_the_limit_and_one_over() {
    // 63 + 1 + 32 + 1 + 31 = 128 bytes.
    let at_limit = format!(
        "{}.{}.{}",
        segment('a', 63),
        segment('b', 32),
        segment('c', 31)
    );
    assert_eq!(at_limit.len(), REVERSE_DNS_MAX_LEN);
    assert!(ReverseDns::parse(&at_limit).is_ok());
    let over = format!("{at_limit}c");
    assert_eq!(over.len(), REVERSE_DNS_MAX_LEN + 1);
    assert_eq!(rejected(&over), ReverseDnsError::TooLong);
    // The length is checked before anything else, however malformed the rest is.
    assert_eq!(rejected(&segment('.', 4096)), ReverseDnsError::TooLong);
}

#[test]
fn errors_never_contain_the_input() {
    let long = format!("secretmarker.{}", segment('x', 200));
    let segment_over = format!("secretmarker.{}", segment('y', 64));
    for value in [
        "secretmarker",
        "secretmarker..x",
        "Secretmarker.x",
        "secretmarker.x-",
        "secretmarker.a b",
        "secretmarker.x.",
        long.as_str(),
        segment_over.as_str(),
    ] {
        let error = rejected(value);
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(
                !rendered.to_ascii_lowercase().contains("secretmarker"),
                "{value:?}: {rendered}"
            );
        }
        let utils: crate::UtilsError = error.into();
        assert!(!utils.to_string().contains("secretmarker"), "{utils}");
    }
}

#[test]
fn errors_name_the_rule_and_the_segment() {
    assert_eq!(
        rejected("com.Bad").to_string(),
        "segment 2 of a reverse-DNS identifier must start with a lowercase ASCII letter"
    );
    let utils: crate::UtilsError = rejected("com").into();
    assert_eq!(
        utils,
        crate::UtilsError::ReverseDns(ReverseDnsError::TooFewSegments)
    );
    assert_eq!(utils.to_string(), "invalid reverse-DNS identifier");
    let source = std::error::Error::source(&utils).map(ToString::to_string);
    assert_eq!(
        source.as_deref(),
        Some("a reverse-DNS identifier must have at least 2 segments separated by '.'")
    );
}

#[test]
fn segments_run_from_the_most_general() {
    let audit = ReverseDns::parse("com.astercosm.forge.audit").unwrap();
    assert_eq!(
        audit.segments().collect::<Vec<_>>(),
        ["com", "astercosm", "forge", "audit"]
    );
}

#[test]
fn is_within_compares_whole_segments() {
    let audit = ReverseDns::new("com.astercosm.forge.audit");
    let forgery = ReverseDns::new("com.astercosm.forgery");
    assert!(audit.is_within(&FORGE));
    assert!(FORGE.is_within(&FORGE), "a namespace is within itself");
    assert!(!forgery.is_within(&FORGE));
    assert!(!FORGE.is_within(&audit));
    assert!(!FORGE.is_within(&forgery));
    assert!(audit.is_within(&ReverseDns::new("com.astercosm")));
    assert!(!audit.is_within(&ReverseDns::new("com.astercosmos")));
}

#[test]
fn literal_and_parsed_values_are_equal() {
    let parsed = ReverseDns::parse("com.astercosm.forge").unwrap();
    assert_eq!(parsed, FORGE);
    let mut set = std::collections::HashSet::new();
    set.insert(FORGE);
    assert!(set.contains(&parsed));
}

#[test]
#[should_panic(expected = "must start with a lowercase ASCII letter")]
fn new_panics_on_an_invalid_value_outside_const_evaluation() {
    let literal: &'static str = std::hint::black_box("Com.x");
    let _ = ReverseDns::new(literal);
}

#[cfg(feature = "serde")]
mod serde {
    use super::super::ReverseDns;

    #[test]
    fn round_trips_as_a_string() {
        let value = ReverseDns::new("com.astercosm.forge.audit");
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, "\"com.astercosm.forge.audit\"");
        assert_eq!(serde_json::from_str::<ReverseDns>(&json).unwrap(), value);
    }

    #[test]
    fn deserialization_validates_without_echoing_the_input() {
        for json in [
            "\"Secretmarker.x\"",
            "\"secretmarker\"",
            "\"secretmarker..x\"",
        ] {
            let error = serde_json::from_str::<ReverseDns>(json).expect_err(json);
            assert!(
                !error
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("secretmarker"),
                "{json}: {error}"
            );
        }
        assert!(serde_json::from_str::<ReverseDns>("42").is_err());
    }

    #[test]
    fn an_over_long_string_is_rejected_by_length() {
        let json = format!("\"{}\"", "a".repeat(4096));
        let error = serde_json::from_str::<ReverseDns>(&json).expect_err("too long");
        assert!(
            error
                .to_string()
                .starts_with("a reverse-DNS identifier must be at most 128 bytes"),
            "{error}"
        );
        // An escaped string reaches the visitor as an owned buffer; it is validated the same way.
        assert_eq!(
            serde_json::from_str::<ReverseDns>("\"com.astercosm\\u002eforge\"").unwrap(),
            ReverseDns::new("com.astercosm.forge")
        );
    }
}

#[test]
fn join_names_under_a_namespace_and_validates_the_whole() {
    let drive = ReverseDns::new("com.astercosm.drive");
    assert_eq!(
        drive.join("config_reload").unwrap().as_str(),
        "com.astercosm.drive.config_reload"
    );
    assert_eq!(
        drive.join("remote-tunnel.node-5").unwrap().as_str(),
        "com.astercosm.drive.remote-tunnel.node-5"
    );
    assert!(drive.join("config_reload").unwrap().is_within(&drive));
    assert_eq!(
        drive.join(""),
        Err(ReverseDnsError::EmptySegment { segment: 4 })
    );
    assert_eq!(
        drive.join("Reload"),
        Err(ReverseDnsError::InvalidSegmentStart { segment: 4 })
    );
    assert_eq!(
        drive.join("a:b"),
        Err(ReverseDnsError::InvalidCharacter { segment: 4 })
    );
    // 19 bytes of namespace, '.', then a suffix: 108 bytes fit exactly, 109 do not.
    let suffix = |len: usize| format!("{}.{}", "a".repeat(54), "b".repeat(len - 55));
    assert_eq!(drive.join(&suffix(108)).unwrap().as_str().len(), 128);
    assert_eq!(drive.join(&suffix(109)), Err(ReverseDnsError::TooLong));
}
