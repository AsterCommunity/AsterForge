use async_trait::async_trait;

use aster_forge_utils::setting::{
    Bounded, Bounds, CountBounds, FiniteF32, NonNegative, Positive, SettingError, SettingProblem,
    Switch,
};

use super::{
    AsyncConfigStore, AsyncRuntimeConfig, RuntimeConfigChange, SyncRuntimeConfig,
    SystemConfigEntry, normalize_parsed, read_parsed,
};
use crate::{ConfigCoreError, ConfigSource, ConfigValueType, ConfigVisibility, Result};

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
        read_parsed(
            &runtime_config.snapshot().await,
            "enabled",
            Switch::from(false)
        )
        .map(bool::from)
        .ok(),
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
    assert_eq!(runtime_config.snapshot().await.get("limit"), Some("10"));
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
    assert_eq!(runtime_config.get("enabled").as_deref(), Some("yes"));

    let changes = runtime_config.replace(vec![config("limit", "10", false)]);

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Removed("enabled".to_string()),
            RuntimeConfigChange::Upserted(config("limit", "10", false)),
        ]
    );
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

/// A product's bounded setting, for the tests.
enum Supersampling {}
impl Bounds for Supersampling {
    const MIN: u64 = 1;
    const MAX: u64 = 4;
    const NAME: &'static str = "supersampling";
}
impl CountBounds for Supersampling {}

/// A stored value is parsed into its type; a missing key is the default; an invalid value is an
/// error naming the key, with the type's rule as its source and never the stored text.
#[test]
fn read_parsed_returns_the_value_the_default_or_a_refusal_naming_the_key() {
    let lookup = std::collections::HashMap::from([
        ("positive".to_owned(), " 5 ".to_owned()),
        ("zero".to_owned(), "0".to_owned()),
        ("switch".to_owned(), "on".to_owned()),
        ("strict".to_owned(), "true".to_owned()),
        ("finite".to_owned(), "2.5".to_owned()),
        ("bounded".to_owned(), "secret-text".to_owned()),
        ("too_large".to_owned(), "9".to_owned()),
    ]);
    let default = Bounded::<Positive>::new::<1>();
    assert_eq!(
        read_parsed(&lookup, "positive", default)
            .map(u64::from)
            .ok(),
        Some(5)
    );
    assert_eq!(
        read_parsed(&lookup, "missing", default).map(u64::from).ok(),
        Some(1)
    );
    assert_eq!(
        read_parsed(&lookup, "zero", Bounded::<NonNegative>::new::<9>())
            .map(u64::from)
            .ok(),
        Some(0)
    );
    assert_eq!(
        read_parsed(&lookup, "switch", Switch::from(false))
            .map(bool::from)
            .ok(),
        Some(true)
    );
    assert_eq!(read_parsed(&lookup, "strict", false).ok(), Some(true));
    assert_eq!(
        read_parsed(&lookup, "finite", FiniteF32::try_from(1.0).unwrap())
            .map(FiniteF32::get)
            .ok(),
        Some(2.5)
    );
    assert_eq!(
        read_parsed(&lookup, "positive", String::new())
            .ok()
            .as_deref(),
        Some(" 5 ")
    );

    let refused = read_parsed(&lookup, "zero", default).unwrap_err();
    assert_eq!(refused.key(), "zero");
    assert_eq!(refused.to_string(), "the stored value of zero is invalid");
    let rule = std::error::Error::source(&refused)
        .and_then(|source| source.downcast_ref::<SettingError>())
        .expect("the setting's refusal");
    assert!(rule.is_for::<Bounded<Positive>>());
    assert_eq!(
        rule.problem(),
        SettingProblem::OutOfRange {
            min: 1,
            max: u64::MAX
        }
    );

    for key in ["bounded", "too_large"] {
        let refused = read_parsed(&lookup, key, Bounded::<Supersampling>::new::<2>()).unwrap_err();
        let chain = format!(
            "{refused}: {}; {refused:?}",
            std::error::Error::source(&refused).unwrap()
        );
        assert!(!chain.contains("secret"), "{chain}");
        assert!(chain.contains("supersampling"), "{chain}");
    }
    assert!(
        read_parsed(&lookup, "switch", false).is_err(),
        "bool is strict"
    );
}

/// The write path parses the value and stores it in its type's form; a refusal names the key and
/// the rule, never the value.
#[test]
fn normalize_parsed_stores_the_canonical_form_and_refuses_with_the_key() {
    let lookup = std::collections::HashMap::<String, String>::new();
    for (value, stored) in [(" yes ", "true"), ("OFF", "false"), ("1", "true")] {
        assert_eq!(
            normalize_parsed::<Switch>(&lookup, "enabled", value).unwrap(),
            stored
        );
    }
    assert_eq!(
        normalize_parsed::<Bounded<Positive>>(&lookup, "interval", " 60 ").unwrap(),
        "60"
    );
    assert_eq!(
        normalize_parsed::<Bounded<Supersampling>>(&lookup, "supersampling", "4").unwrap(),
        "4"
    );
    assert_eq!(
        normalize_parsed::<FiniteF32>(&lookup, "scale", " 11.5 ").unwrap(),
        "11.5"
    );
    assert_eq!(
        normalize_parsed::<bool>(&lookup, "strict", "true").unwrap(),
        "true"
    );

    for (error, rule) in [
        (
            normalize_parsed::<Bounded<Supersampling>>(&lookup, "supersampling", "secret-5"),
            "supersampling must be a whole number",
        ),
        (
            normalize_parsed::<Bounded<Supersampling>>(&lookup, "supersampling", "5"),
            "supersampling must be between 1 and 4",
        ),
        (
            normalize_parsed::<FiniteF32>(&lookup, "supersampling", "NaN"),
            "number must be a finite number",
        ),
    ] {
        let error = error.unwrap_err();
        assert!(
            matches!(&error, ConfigCoreError::RejectedValue { key, .. } if key == "supersampling"),
            "{error:?}"
        );
        assert_eq!(error.to_string(), "config supersampling was rejected");
        assert_eq!(std::error::Error::source(&error).unwrap().to_string(), rule);
        assert!(!format!("{error:?}").contains("secret"), "{error:?}");
    }
    // The normalizer has the registry's shape.
    let _: crate::ConfigNormalizer = normalize_parsed::<Bounded<Positive>>;
}

mod logging;
