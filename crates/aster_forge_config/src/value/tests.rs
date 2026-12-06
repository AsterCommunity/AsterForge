use super::{
    ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility, config_value_audit_string,
    normalize_string_enum_set_selection, parse_single_string_enum_selection,
    parse_string_array_config_value, parse_string_enum_set_selection, present_config_value,
    validate_storage_value,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestEnum {
    Fast,
    Balanced,
    Quality,
}

const TEST_ENUMS: &[TestEnum] = &[TestEnum::Fast, TestEnum::Balanced, TestEnum::Quality];

fn parse_test_enum(value: &str) -> Option<TestEnum> {
    match value {
        "fast" => Some(TestEnum::Fast),
        "balanced" => Some(TestEnum::Balanced),
        "quality" => Some(TestEnum::Quality),
        _ => None,
    }
}

fn display_test_enum(value: TestEnum) -> &'static str {
    match value {
        TestEnum::Fast => "fast",
        TestEnum::Balanced => "balanced",
        TestEnum::Quality => "quality",
    }
}

#[test]
fn value_type_round_trips_storage_names() {
    let cases = [
        (ConfigValueType::String, "string"),
        (ConfigValueType::Multiline, "multiline"),
        (ConfigValueType::StringArray, "string_array"),
        (ConfigValueType::StringEnum, "string_enum"),
        (ConfigValueType::StringEnumSet, "string_enum_set"),
        (ConfigValueType::Number, "number"),
        (ConfigValueType::Boolean, "boolean"),
    ];

    for (value_type, name) in cases {
        assert_eq!(value_type.as_str(), name);
        assert_eq!(value_type.to_string(), name);
        assert_eq!(ConfigValueType::from_str_name(name), Some(value_type));
    }
    assert_eq!(ConfigValueType::from_str_name("unknown"), None);
}

#[test]
fn source_and_visibility_round_trip_storage_names() {
    assert_eq!(
        ConfigSource::from_str_name("system"),
        Some(ConfigSource::System)
    );
    assert_eq!(
        ConfigSource::from_str_name("custom"),
        Some(ConfigSource::Custom)
    );
    assert_eq!(ConfigSource::from_str_name("other"), None);

    assert_eq!(
        ConfigVisibility::from_str_name("private"),
        Some(ConfigVisibility::Private)
    );
    assert_eq!(
        ConfigVisibility::from_str_name("public"),
        Some(ConfigVisibility::Public)
    );
    assert_eq!(
        ConfigVisibility::from_str_name("authenticated"),
        Some(ConfigVisibility::Authenticated)
    );
    assert_eq!(ConfigVisibility::from_str_name("other"), None);
    assert!(ConfigVisibility::Public.visible_to_public());
    assert!(ConfigVisibility::Authenticated.visible_to_authenticated());
}

#[test]
fn config_value_converts_storage_arrays_and_scalars() {
    assert_eq!(
        ConfigValue::from_storage(ConfigValueType::String, "hello".to_string()).unwrap(),
        ConfigValue::String("hello".to_string())
    );
    assert_eq!(
        ConfigValue::from_storage(ConfigValueType::StringArray, r#"["a","b"]"#.to_string(),)
            .unwrap(),
        ConfigValue::StringArray(vec!["a".to_string(), "b".to_string()])
    );

    let array = ConfigValue::StringArray(vec!["a".to_string(), "b".to_string()]);
    assert_eq!(
        array
            .to_storage_for_type(ConfigValueType::StringEnumSet)
            .unwrap(),
        r#"["a","b"]"#
    );
    assert!(array.to_storage_for_type(ConfigValueType::String).is_err());
}

#[test]
fn config_value_presentation_redacts_and_falls_back_lossily() {
    let mut saw_error = false;
    let value = present_config_value(
        ConfigValueType::StringArray,
        "not json".to_string(),
        false,
        |_| saw_error = true,
    );
    assert!(saw_error);
    assert_eq!(value, ConfigValue::StringArray(Vec::new()));

    let value = present_config_value(
        ConfigValueType::StringArray,
        r#"["secret"]"#.to_string(),
        true,
        |_| unreachable!("redacted values should not parse storage"),
    );
    assert_eq!(
        value,
        ConfigValue::String(ConfigValue::REDACTED.to_string())
    );
}

#[test]
fn config_value_audit_string_redacts_and_serializes_lossily() {
    let audit = config_value_audit_string(
        ConfigValueType::StringArray,
        r#"["b","a"]"#.to_string(),
        false,
        |_| unreachable!("valid storage should not report errors"),
    );
    assert_eq!(audit, r#"["b","a"]"#);

    let audit =
        config_value_audit_string(ConfigValueType::String, "secret".to_string(), true, |_| {
            unreachable!("redacted values should not parse storage")
        });
    assert_eq!(audit, ConfigValue::REDACTED);

    let mut saw_error = false;
    let audit = config_value_audit_string(
        ConfigValueType::StringArray,
        "not json".to_string(),
        false,
        |_| saw_error = true,
    );
    assert!(saw_error);
    assert_eq!(audit, "[]");
}

#[test]
fn storage_value_validation_enforces_structural_types() {
    assert!(validate_storage_value(ConfigValueType::Boolean, "true").is_ok());
    assert!(validate_storage_value(ConfigValueType::Boolean, "yes").is_err());

    assert!(validate_storage_value(ConfigValueType::Number, "1.5").is_ok());
    assert!(validate_storage_value(ConfigValueType::Number, "abc").is_err());

    // f64 parsing accepts non-finite literals, but NaN/inf stored as config
    // would propagate into every reader's arithmetic.
    assert!(validate_storage_value(ConfigValueType::Number, "NaN").is_err());
    assert!(validate_storage_value(ConfigValueType::Number, "inf").is_err());
    assert!(validate_storage_value(ConfigValueType::Number, "-inf").is_err());
    assert!(validate_storage_value(ConfigValueType::Number, "1e308").is_ok());

    assert!(validate_storage_value(ConfigValueType::StringArray, r#"["a"]"#).is_ok());
    assert!(validate_storage_value(ConfigValueType::StringArray, r#""a""#).is_err());
    assert!(validate_storage_value(ConfigValueType::StringEnumSet, r#"["a"]"#).is_ok());
    assert!(validate_storage_value(ConfigValueType::StringEnumSet, r#""a""#).is_err());

    assert!(validate_storage_value(ConfigValueType::String, "anything").is_ok());
    assert!(validate_storage_value(ConfigValueType::StringEnum, "anything").is_ok());
    assert!(validate_storage_value(ConfigValueType::Multiline, "line\nline").is_ok());
}

#[test]
fn single_string_enum_selection_accepts_scalar_and_legacy_single_array() {
    let parse = |value: &str| match value {
        "fast" | "quality" => Some(value.to_string()),
        _ => None,
    };

    assert_eq!(
        parse_single_string_enum_selection(" fast ", "preview_profile", "fast or quality", parse)
            .unwrap(),
        "fast"
    );
    assert_eq!(
        parse_single_string_enum_selection(
            r#"["quality"]"#,
            "preview_profile",
            "fast or quality",
            parse,
        )
        .unwrap(),
        "quality"
    );
}

#[test]
fn single_string_enum_selection_rejects_invalid_legacy_arrays_and_values() {
    let parse = |value: &str| (value == "fast").then_some(value.to_string());

    assert!(parse_single_string_enum_selection(r"[]", "preview_profile", "fast", parse).is_err());
    assert!(
        parse_single_string_enum_selection(
            r#"["fast","quality"]"#,
            "preview_profile",
            "fast",
            parse,
        )
        .is_err()
    );
    assert!(
        parse_single_string_enum_selection(r#"["unknown"]"#, "preview_profile", "fast", parse,)
            .is_err()
    );
    assert!(
        parse_single_string_enum_selection("unknown", "preview_profile", "fast", parse).is_err()
    );
}

#[test]
fn string_array_config_value_parses_json_string_arrays() {
    assert_eq!(
        parse_string_array_config_value(r#"["a","b"]"#, "domains").unwrap(),
        vec!["a".to_string(), "b".to_string()]
    );
    assert!(parse_string_array_config_value(r#""a""#, "domains").is_err());
    assert!(parse_string_array_config_value(r"[1]", "domains").is_err());
}

#[test]
fn string_enum_set_selection_rejects_unknown_and_duplicate_values() {
    assert_eq!(
        parse_string_enum_set_selection(
            r#"["quality","fast"]"#,
            "preview_profiles",
            "preview profile",
            parse_test_enum,
        )
        .unwrap(),
        vec![TestEnum::Quality, TestEnum::Fast]
    );
    assert!(
        parse_string_enum_set_selection(
            r#"["fast","unknown"]"#,
            "preview_profiles",
            "preview profile",
            parse_test_enum,
        )
        .is_err()
    );
    assert!(
        parse_string_enum_set_selection(
            r#"["fast","fast"]"#,
            "preview_profiles",
            "preview profile",
            parse_test_enum,
        )
        .is_err()
    );
}

#[test]
fn string_enum_set_selection_normalizes_to_authoritative_order() {
    assert_eq!(
        normalize_string_enum_set_selection(
            r#"["quality","fast"]"#,
            "preview_profiles",
            "preview profile",
            TEST_ENUMS,
            parse_test_enum,
            display_test_enum,
        )
        .unwrap(),
        vec!["fast", "quality"]
    );
    assert_eq!(
        normalize_string_enum_set_selection(
            r"[]",
            "preview_profiles",
            "preview profile",
            TEST_ENUMS,
            parse_test_enum,
            display_test_enum,
        )
        .unwrap(),
        Vec::<&'static str>::new()
    );
}

fn assert_value_free(error: &impl std::fmt::Display, fragments: &[&str]) {
    let message = error.to_string();
    for fragment in fragments {
        assert!(
            !message.contains(fragment),
            "{message:?} embeds the value fragment {fragment:?}"
        );
    }
}

#[test]
fn string_array_errors_describe_the_shape_without_echoing_the_value() {
    let long = format!("\"{}\"", "alice@secret.example,".repeat(500));
    let cases: [(&str, &str, &[&str]); 11] = [
        (
            r#""alice@secret.example""#,
            "is a JSON string",
            &["alice", "secret"],
        ),
        (
            r#"{"alice":"secret"}"#,
            "is a JSON object",
            &["alice", "secret"],
        ),
        ("null", "is a JSON null", &[]),
        ("true", "is a JSON boolean", &[]),
        ("42", "is a JSON number", &["42"]),
        (
            r#"["ok.example", 7, "secret.example"]"#,
            "has a JSON number at index 1",
            &["ok.example", "secret", "7"],
        ),
        (
            r#"["ok.example", ["secret.example"]]"#,
            "has a JSON array at index 1",
            &["ok.example", "secret"],
        ),
        (
            r#"["ok.example", {"secret": true}]"#,
            "has a JSON object at index 1",
            &["secret"],
        ),
        (
            r#"["ok.example", null]"#,
            "has a JSON null at index 1",
            &["ok.example"],
        ),
        (
            r#"["alice@secret.example""#,
            "is not valid JSON (line 1, column 23)",
            &["alice", "secret"],
        ),
        (
            "alice@secret.example",
            "is not valid JSON (line 1, column 1)",
            &["alice", "secret"],
        ),
    ];
    for (value, shape, fragments) in cases {
        let error =
            parse_string_array_config_value(value, "auth_local_email_allowlist").unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "config auth_local_email_allowlist must be a JSON array of strings, but {shape}"
            ),
            "{value}"
        );
        assert_value_free(&error, fragments);
    }
    let error = parse_string_array_config_value(&long, "domains").unwrap_err();
    assert_eq!(
        error.to_string(),
        "config domains must be a JSON array of strings, but is a JSON string"
    );
    assert_value_free(&error, &["alice", "secret"]);

    // validate_storage_value reports through the same path.
    let error =
        validate_storage_value(ConfigValueType::StringArray, r#""secret.example""#).unwrap_err();
    assert_value_free(&error, &["secret"]);
}

#[test]
fn enum_selection_errors_report_positions_not_values() {
    let error = parse_string_enum_set_selection(
        r#"["fast","secret-profile"]"#,
        "preview_profiles",
        "preview profile",
        parse_test_enum,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "config preview_profiles has an unknown preview profile at index 1"
    );
    let error = parse_string_enum_set_selection(
        r#"["fast","quality","fast"]"#,
        "preview_profiles",
        "preview profile",
        parse_test_enum,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "config preview_profiles has a duplicate preview profile at index 2"
    );
    let error = parse_string_enum_set_selection(
        r#"[1, "secret-profile"]"#,
        "preview_profiles",
        "preview profile",
        parse_test_enum,
    )
    .unwrap_err();
    assert_value_free(&error, &["secret"]);

    let error = parse_single_string_enum_selection(
        r#"["secret-profile", 3"#,
        "preview_profile",
        "fast, balanced, quality",
        parse_test_enum,
    )
    .unwrap_err();
    assert!(error.to_string().contains("is not valid JSON"));
    assert_value_free(&error, &["secret"]);
    let error = parse_single_string_enum_selection(
        r#"[{"secret": 1}]"#,
        "preview_profile",
        "fast, balanced, quality",
        parse_test_enum,
    )
    .unwrap_err();
    assert!(error.to_string().ends_with("has a JSON object at index 0"));
    assert_value_free(&error, &["secret"]);
}

#[test]
fn lossy_storage_reads_report_shape_without_value_fragments() {
    for value_type in [ConfigValueType::StringArray, ConfigValueType::StringEnumSet] {
        for (stored, shape) in [
            (r#""alice@secret.example""#, "is a JSON string"),
            (
                r#"["ok.example", {"alice@secret.example": 1}]"#,
                "has a JSON object at index 1",
            ),
            (r#"["alice@secret.example""#, "is not valid JSON"),
        ] {
            let mut reported = None;
            let value = ConfigValue::from_storage_lossy(value_type, stored.to_owned(), |error| {
                reported = Some(error.to_string());
            });
            assert_eq!(value, ConfigValue::StringArray(Vec::new()), "{stored}");
            let reported = reported.expect("malformed storage should be reported");
            assert!(reported.contains(shape), "{reported}");
            assert!(reported.starts_with(value_type.as_str()), "{reported}");
            assert_value_free(&reported, &["alice", "secret", "ok.example"]);
        }
    }
    // Well-formed arrays, including personal data, still parse.
    assert_eq!(
        ConfigValue::from_storage(
            ConfigValueType::StringArray,
            r#" ["alice@secret.example"] "#.to_owned()
        )
        .unwrap(),
        ConfigValue::StringArray(vec!["alice@secret.example".to_owned()])
    );
}

#[test]
fn storage_and_selection_errors_are_typed() {
    use crate::{ConfigCoreError, ConfigValue, ConfigValueProblem};

    let error = validate_storage_value(ConfigValueType::Boolean, "yes").unwrap_err();
    assert!(matches!(
        error,
        ConfigCoreError::InvalidStorageValue {
            value_type: ConfigValueType::Boolean,
            problem: ConfigValueProblem::NotBoolean
        }
    ));
    assert_eq!(
        error.to_string(),
        "boolean config value must be 'true' or 'false'"
    );
    assert!(matches!(
        ConfigValue::from("a").to_storage_for_type(ConfigValueType::StringArray),
        Err(ConfigCoreError::InvalidStorageValue {
            problem: ConfigValueProblem::NotStringArray { found: "string" },
            ..
        })
    ));
    assert!(matches!(
        parse_single_string_enum_selection(
            r#"["fast","quality"]"#,
            "profile",
            "fast",
            parse_test_enum
        ),
        Err(ConfigCoreError::InvalidValue {
            problem: ConfigValueProblem::NotExactlyOne,
            ..
        })
    ));
    let error =
        parse_single_string_enum_selection("secret", "profile", "fast, balanced", parse_test_enum)
            .unwrap_err();
    assert!(matches!(
        &error,
        ConfigCoreError::InvalidValue {
            key,
            problem: ConfigValueProblem::NotAllowed { allowed: "fast, balanced" }
        } if key == "profile"
    ));
    assert_eq!(
        error.to_string(),
        "config profile must be one of: fast, balanced"
    );
}
