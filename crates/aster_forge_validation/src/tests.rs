mod input_limit;

use super::*;
use crate::display::{DisplayText, PublicAssetUrl, TextBounds};
use crate::email::policy::{
    EmailPolicyList, normalize_email_policy_domain, normalize_email_policy_email,
    normalized_email_and_domain, parse_email_policy_item,
};
use crate::email::{NormalizedEmail, validate_email};
use crate::filename::{storage_path_from_blob_key, validate_name};

pub(crate) fn assert_log_safe(error: &ValidationError, input: &str) {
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
