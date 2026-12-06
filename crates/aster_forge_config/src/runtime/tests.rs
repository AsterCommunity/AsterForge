use async_trait::async_trait;

use super::{
    AsyncConfigStore, AsyncRuntimeConfig, RuntimeConfigChange, SyncRuntimeConfig,
    SystemConfigEntry, normalize_bool_config_value, normalize_bounded_u8_config_value,
    normalize_bounded_u64_config_value, normalize_finite_f32_config_value,
    normalize_non_negative_u64_config_value, normalize_positive_u32_config_value,
    normalize_positive_u64_config_value, normalize_strict_bool_config_value, parse_bool_like_value,
    parse_bounded_u8, parse_bounded_u64, parse_finite_f32, parse_non_negative_u64,
    parse_positive_i32, parse_positive_u32, parse_positive_u64, parse_strict_bool_value, read_bool,
    read_bounded_u8, read_bounded_u64, read_finite_f32, read_non_negative_u64, read_positive_i32,
    read_positive_u32, read_positive_u64, read_positive_usize,
};
use crate::{
    ConfigCoreError, ConfigSource, ConfigValueProblem, ConfigValueType, ConfigVisibility, Result,
};

pub(super) fn config(key: &str, value: &str, requires_restart: bool) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: key.to_string(),
        value: value.to_string(),
        value_type: ConfigValueType::String,
        requires_restart,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        category: "general".to_string(),
        description: "test config".to_string(),
        namespace: String::new(),
        updated_at: chrono::DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

pub(super) struct StaticStore(pub(super) Vec<SystemConfigEntry>);

#[async_trait]
impl AsyncConfigStore for StaticStore {
    async fn load_all(&self) -> Result<Vec<SystemConfigEntry>> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn reload_replaces_snapshot_and_reports_changes() {
    let runtime_config = AsyncRuntimeConfig::new();

    let changes = runtime_config
        .reload(&StaticStore(vec![config("enabled", "yes", false)]))
        .await
        .unwrap();

    assert_eq!(changes.len(), 1);
    assert_eq!(
        runtime_config.snapshot().await.get_bool("enabled"),
        Some(true)
    );

    let changes = runtime_config
        .reload(&StaticStore(vec![config("limit", "10", false)]))
        .await
        .unwrap();

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Removed("enabled".to_string()),
            RuntimeConfigChange::Upserted(config("limit", "10", false)),
        ]
    );
    assert_eq!(runtime_config.snapshot().await.get_u64("limit"), Some(10));
}

#[tokio::test]
async fn apply_ignores_hot_update_for_restart_required_existing_value() {
    let runtime_config = AsyncRuntimeConfig::new();
    runtime_config
        .apply(config("static_key", "old", false))
        .await;

    let change = runtime_config
        .apply(config("static_key", "new", true))
        .await;

    assert_eq!(change, None);
    assert_eq!(
        runtime_config.get("static_key").await.as_deref(),
        Some("old")
    );
}

#[tokio::test]
async fn reload_preserves_restart_required_existing_values() {
    let runtime_config = AsyncRuntimeConfig::new();
    // First load inserts restart-only keys normally: nothing to preserve yet.
    runtime_config
        .reload(&StaticStore(vec![
            config("static_key", "old", true),
            config("hot_key", "v1", false),
        ]))
        .await
        .unwrap();

    let changes = runtime_config
        .reload(&StaticStore(vec![
            // Restart-only and already present: kept until restart.
            config("static_key", "new", true),
            // Hot key updates as usual.
            config("hot_key", "v2", false),
            // Restart-only but new: inserted on first sight.
            config("fresh_static", "fresh", true),
        ]))
        .await
        .unwrap();

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Upserted(config("fresh_static", "fresh", true)),
            RuntimeConfigChange::Upserted(config("hot_key", "v2", false)),
        ]
    );
    assert_eq!(
        runtime_config.get("static_key").await.as_deref(),
        Some("old")
    );
    assert_eq!(runtime_config.get("hot_key").await.as_deref(), Some("v2"));
    assert_eq!(
        runtime_config.get("fresh_static").await.as_deref(),
        Some("fresh")
    );
}

#[test]
fn sync_runtime_config_supports_hot_reads_and_diffs() {
    let runtime_config = SyncRuntimeConfig::new();

    let changes = runtime_config.replace(vec![config("enabled", "yes", false)]);

    assert_eq!(changes.len(), 1);
    assert_eq!(runtime_config.get_bool("enabled"), Some(true));

    let changes = runtime_config.replace(vec![config("limit", "10", false)]);

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Removed("enabled".to_string()),
            RuntimeConfigChange::Upserted(config("limit", "10", false)),
        ]
    );
    assert_eq!(runtime_config.get_u64("limit"), Some(10));
    assert_eq!(runtime_config.snapshot().get("limit"), Some("10"));
}

#[test]
fn sync_runtime_config_ignores_restart_required_hot_update() {
    let runtime_config = SyncRuntimeConfig::new();
    runtime_config.apply(config("static_key", "old", false));

    let change = runtime_config.apply(config("static_key", "new", true));

    assert_eq!(change, None);
    assert_eq!(runtime_config.get("static_key").as_deref(), Some("old"));
}

#[test]
fn sync_replace_preserves_restart_required_existing_values() {
    let runtime_config = SyncRuntimeConfig::new();
    // First load inserts restart-only keys normally: nothing to preserve yet.
    runtime_config.replace(vec![
        config("static_key", "old", true),
        config("flagged_key", "old", false),
        config("hot_key", "v1", false),
    ]);

    let changes = runtime_config.replace(vec![
        // Restart-only and already present: kept until restart.
        config("static_key", "new", true),
        // The incoming row's flag decides, so this row is also kept;
        // the restart-required flag update itself is deferred.
        config("flagged_key", "new", true),
        // Hot key updates as usual.
        config("hot_key", "v2", false),
        // Restart-only but new: inserted on first sight.
        config("fresh_static", "fresh", true),
    ]);

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Upserted(config("fresh_static", "fresh", true)),
            RuntimeConfigChange::Upserted(config("hot_key", "v2", false)),
        ]
    );
    assert_eq!(runtime_config.get("static_key").as_deref(), Some("old"));
    assert_eq!(runtime_config.get("hot_key").as_deref(), Some("v2"));
    assert_eq!(runtime_config.get("fresh_static").as_deref(), Some("fresh"));
    // The whole record is preserved, including its flags.
    assert_eq!(
        runtime_config.get_model("flagged_key"),
        Some(config("flagged_key", "old", false))
    );
}

#[test]
fn runtime_value_parsers_accept_expected_shapes() {
    assert_eq!(parse_bool_like_value(" yes "), Some(true));
    assert_eq!(parse_bool_like_value("off"), Some(false));
    assert_eq!(parse_bool_like_value("maybe"), None);
    assert_eq!(parse_strict_bool_value(" true "), Some(true));
    assert_eq!(parse_strict_bool_value("false"), Some(false));
    assert_eq!(parse_strict_bool_value("yes"), None);
    assert_eq!(parse_positive_u64("42"), Some(42));
    assert_eq!(parse_positive_u64("0"), None);
    assert_eq!(parse_positive_u32("42"), Some(42));
    assert_eq!(parse_positive_u32("4294967296"), None);
    assert_eq!(parse_non_negative_u64("0"), Some(0));
    assert_eq!(parse_non_negative_u64("-1"), None);
    assert_eq!(parse_bounded_u64("5", 4, 8), Some(5));
    assert_eq!(parse_bounded_u64("3", 4, 8), None);
    assert_eq!(parse_bounded_u64("9", 4, 8), None);
    assert_eq!(parse_bounded_u8("4", 1, 4), Some(4));
    assert_eq!(parse_bounded_u8("5", 1, 4), None);
    assert_eq!(parse_positive_i32("12"), Some(12));
    assert_eq!(parse_positive_i32("2147483648"), None);
    assert_eq!(parse_finite_f32("1.5"), Some(1.5));
    assert_eq!(parse_finite_f32("NaN"), None);
    assert_eq!(parse_finite_f32("inf"), None);
}

#[test]
fn runtime_value_readers_use_defaults_for_invalid_values() {
    let lookup = std::collections::HashMap::from([
        ("positive".to_string(), "5".to_string()),
        ("zero".to_string(), "0".to_string()),
        ("bool".to_string(), "on".to_string()),
        ("bad".to_string(), "nope".to_string()),
        ("bounded".to_string(), "7".to_string()),
        ("bounded_u8".to_string(), "4".to_string()),
        ("out_of_range".to_string(), "12".to_string()),
        ("too_large_i32".to_string(), "2147483648".to_string()),
        ("finite".to_string(), "2.5".to_string()),
        ("nan".to_string(), "NaN".to_string()),
    ]);

    assert_eq!(read_positive_u64(&lookup, "positive", 1), 5);
    assert_eq!(read_positive_u32(&lookup, "positive", 1), 5);
    assert_eq!(read_positive_u64(&lookup, "zero", 1), 1);
    assert_eq!(read_non_negative_u64(&lookup, "zero", 9), 0);
    assert_eq!(read_bounded_u64(&lookup, "bounded", 1, 4, 8), 7);
    assert_eq!(read_bounded_u8(&lookup, "bounded_u8", 1, 1, 4), 4);
    assert_eq!(read_bounded_u64(&lookup, "out_of_range", 1, 4, 8), 1);
    assert_eq!(read_bounded_u8(&lookup, "out_of_range", 1, 1, 4), 1);
    assert!(read_bool(&lookup, "bool", false));
    assert!(read_bool(&lookup, "bad", true));
    assert_eq!(read_positive_i32(&lookup, "too_large_i32", 3), 3);
    assert_eq!(
        read_finite_f32(&lookup, "finite", 1.0).to_bits(),
        2.5_f32.to_bits()
    );
    assert_eq!(
        read_finite_f32(&lookup, "nan", 1.0).to_bits(),
        1.0_f32.to_bits()
    );
    assert_eq!(read_positive_usize(&lookup, "positive", 1), 5);
}

#[test]
fn positive_u64_normalizer_trims_and_rejects_invalid_values() {
    assert_eq!(
        normalize_positive_u64_config_value("interval", " 60 ").unwrap(),
        "60"
    );
    assert!(normalize_positive_u64_config_value("interval", "0").is_err());
    assert!(normalize_positive_u64_config_value("interval", "abc").is_err());
}

#[test]
fn numeric_normalizers_trim_and_reject_invalid_values() {
    assert_eq!(
        normalize_bool_config_value("enabled", " yes ").unwrap(),
        "true"
    );
    assert_eq!(
        normalize_bool_config_value("enabled", "OFF").unwrap(),
        "false"
    );
    assert!(normalize_bool_config_value("enabled", "sometimes").is_err());
    assert_eq!(
        normalize_strict_bool_config_value("strict_enabled", " true ").unwrap(),
        "true"
    );
    assert!(normalize_strict_bool_config_value("strict_enabled", "yes").is_err());
    assert_eq!(
        normalize_positive_u32_config_value("width", " 430 ").unwrap(),
        "430"
    );
    assert!(normalize_positive_u32_config_value("width", "0").is_err());
    assert_eq!(
        normalize_non_negative_u64_config_value("max_age", " 0 ").unwrap(),
        "0"
    );
    assert!(normalize_non_negative_u64_config_value("max_age", "-1").is_err());
    assert_eq!(
        normalize_bounded_u64_config_value("length", "5", 4, 8).unwrap(),
        "5"
    );
    assert!(normalize_bounded_u64_config_value("length", "9", 4, 8).is_err());
    assert_eq!(
        normalize_bounded_u8_config_value("supersampling", "4", 1, 4).unwrap(),
        "4"
    );
    assert!(normalize_bounded_u8_config_value("supersampling", "5", 1, 4).is_err());
    assert_eq!(
        normalize_finite_f32_config_value("scale", " 11.5 ").unwrap(),
        "11.5"
    );
    assert!(normalize_finite_f32_config_value("scale", "NaN").is_err());
}

#[test]
fn normalizer_errors_name_the_key_and_rule_but_never_the_value() {
    let cases: [(Result<String>, &str, ConfigValueProblem); 6] = [
        (
            normalize_positive_u64_config_value("interval", "secret-0"),
            "config interval must be a positive integer",
            ConfigValueProblem::NotPositiveInteger,
        ),
        (
            normalize_non_negative_u64_config_value("retries", "-1"),
            "config retries must be a non-negative integer",
            ConfigValueProblem::NotNonNegativeInteger,
        ),
        (
            normalize_bounded_u64_config_value("ttl", "99", 1, 60),
            "config ttl must be between 1 and 60",
            ConfigValueProblem::OutOfRange { min: 1, max: 60 },
        ),
        (
            normalize_bounded_u8_config_value("level", "9", 1, 5),
            "config level must be between 1 and 5",
            ConfigValueProblem::OutOfRange { min: 1, max: 5 },
        ),
        (
            normalize_strict_bool_config_value("enabled", "secret"),
            "config enabled must be 'true' or 'false'",
            ConfigValueProblem::NotBoolean,
        ),
        (
            normalize_finite_f32_config_value("ratio", "NaN"),
            "config ratio must be a finite number",
            ConfigValueProblem::NotFiniteNumber,
        ),
    ];
    for (result, text, expected) in cases {
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), text);
        assert!(!format!("{error:?}").contains("secret"), "{error:?}");
        assert!(
            matches!(error, ConfigCoreError::InvalidValue { problem, .. } if problem == expected),
            "{text}"
        );
    }
}

mod logging;
