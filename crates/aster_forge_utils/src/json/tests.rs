use std::error::Error as _;

use serde_json::error::Category;

use super::{JsonCodecError, JsonDirection};

const CANARY: &str = "SECRET-payload-canary";

fn data_error() -> JsonCodecError {
    let raw = serde_json::from_str::<std::collections::HashMap<String, u64>>(&format!(
        r#"{{"count": "{CANARY}"}}"#
    ))
    .expect_err("a string is not a count");
    JsonCodecError::decode(raw)
}

#[test]
fn display_and_debug_keep_only_structured_facts() {
    let error = data_error();
    assert_eq!(error.direction(), JsonDirection::Decode);
    assert_eq!(error.category(), Category::Data);
    assert_eq!(
        error.to_string(),
        format!(
            "JSON decoding failed (data error at line 1, column {})",
            error.column()
        )
    );
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(CANARY), "{text}");
    }
    assert!(error.source().is_none(), "the raw error is not a source");
}

#[test]
fn the_raw_error_is_only_behind_the_accessor() {
    let error = data_error();
    assert!(error.serde_error().to_string().contains(CANARY));
}

#[test]
fn syntax_errors_name_the_position() {
    let raw = serde_json::from_str::<serde_json::Value>("[1,\n 2,").expect_err("truncated");
    let error = JsonCodecError::decode(raw);
    assert_eq!(error.category(), Category::Eof);
    assert_eq!(error.line(), 2);
    assert!(
        error
            .to_string()
            .starts_with("JSON decoding failed (end-of-input error at line 2")
    );
}
