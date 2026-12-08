//! Store tests on `SQLite`, over the table the domain's migrations create. The startup contract,
//! the lock contention, the interleavings and the facade on every backend are in
//! `tests/system_config_table.rs`.

use aster_forge_db::ExecuteSql as _;
use chrono::{TimeZone, Utc};
use sea_orm::{ConnectOptions, Database, DatabaseConnection};

use aster_forge_db::lock::Locked;
use aster_forge_db::schema::ForgeStore;
use aster_forge_db::transaction;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

use super::{
    ConfigAudience, ConfigSensitivity, SeedReport, Seeded, SystemConfigPageRequest,
    SystemConfigStore, SystemConfigStoreConfig, SystemConfigStoreError, SystemConfigUpsert,
};
use crate::{
    ConfigDefinition, ConfigRegistry, ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility,
    config_value_audit_string,
};

const PRIMARY_KEY: &str = "primary_key";
const ARRAY_KEY: &str = "array_key";
const DEPRECATED_KEY: &str = "deprecated_key";

fn primary_default() -> String {
    "primary default".to_owned()
}

fn array_default() -> String {
    "[\"https://example.com\"]".to_owned()
}

const PRIMARY: ConfigDefinition = ConfigDefinition {
    key: PRIMARY_KEY,
    default_fn: primary_default,
    value_type: ConfigValueType::String,
    category: "site.branding",
    description: "Primary config",
    ..ConfigDefinition::private_system()
};

const ARRAY: ConfigDefinition = ConfigDefinition {
    key: ARRAY_KEY,
    default_fn: array_default,
    value_type: ConfigValueType::StringArray,
    category: "site.public",
    description: "Array config",
    visibility: ConfigVisibility::Public,
    ..ConfigDefinition::private_system()
};

static REGISTRY: ConfigRegistry = ConfigRegistry::new(&[PRIMARY, ARRAY]);
static DUPLICATE_REGISTRY: ConfigRegistry =
    ConfigRegistry::new(&[PRIMARY, ConfigDefinition { ..PRIMARY }]);
const CONFIG: SystemConfigStoreConfig = SystemConfigStoreConfig::new(&REGISTRY, &[DEPRECATED_KEY]);

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// One in-memory `SQLite` database (a single connection, so every handle sees it).
async fn memory_db() -> DatabaseConnection {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    Database::connect(options)
        .await
        .expect("sqlite memory database")
}

/// The domain's migrations on `db`, and the store connected from the result.
async fn store_on(db: &DatabaseConnection, config: SystemConfigStoreConfig) -> SystemConfigStore {
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-config-store-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the config migrations run");
    SystemConfigStore::connect_with(&ready, config).expect("the store connects")
}

async fn sqlite_store() -> SystemConfigStore {
    store_on(&memory_db().await, CONFIG).await
}

fn upsert(key: &str) -> SystemConfigUpsert<'_> {
    SystemConfigUpsert {
        key,
        value: "value",
        visibility: None,
        sensitivity: None,
        updated_by: None,
    }
}

fn key_not_found(error: &SystemConfigStoreError) -> Option<&str> {
    match error {
        SystemConfigStoreError::KeyNotFound { key } => Some(key),
        _ => None,
    }
}

#[tokio::test]
async fn ensure_defaults_inserts_once_repairs_metadata_and_deletes_deprecated_keys() {
    let store = sqlite_store().await;
    store.upsert(upsert(DEPRECATED_KEY)).await.expect("custom");
    assert_eq!(
        store.ensure_defaults().await.expect("seed"),
        SeedReport {
            inserted: 2,
            deprecated_deleted: 1
        }
    );
    assert!(store.find(DEPRECATED_KEY).await.expect("find").is_none());
    assert_eq!(
        store.ensure_defaults().await.expect("seed again"),
        SeedReport {
            inserted: 0,
            deprecated_deleted: 0
        }
    );

    store
        .db
        .execute_sql(
            "UPDATE aster_forge_system_config SET value_type = 'number', \
             requires_restart = true, is_sensitive = true, visibility = 'authenticated', \
             category = 'wrong', description = 'wrong', value = 'kept' WHERE key = 'primary_key'",
        )
        .await
        .expect("damage the metadata");
    store.ensure_defaults().await.expect("repair");
    let repaired = store.find(PRIMARY_KEY).await.expect("find").expect("row");
    assert_eq!(repaired.source, ConfigSource::System);
    assert_eq!(repaired.value_type, ConfigValueType::String);
    assert!(!repaired.requires_restart);
    assert!(
        repaired.is_sensitive,
        "seeding never clears sensitivity: the value stays redacted"
    );
    assert_eq!(repaired.visibility, ConfigVisibility::Private);
    assert_eq!(repaired.category, "site.branding");
    assert_eq!(repaired.description, "Primary config");
    assert_eq!(
        repaired.value, "kept",
        "the stored value is never overwritten"
    );
}

/// A sensitive custom row whose key a registry now declares as not sensitive is taken over as a
/// system row and stays sensitive on every later seeding: its value was redacted and must not
/// start showing. A custom row that was not sensitive takes the registry's sensitivity.
#[tokio::test]
async fn a_taken_over_sensitive_custom_row_stays_sensitive() {
    let store = sqlite_store().await;
    store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert(PRIMARY_KEY)
        })
        .await
        .expect_err("the registry declares the key: no sensitivity on it");
    store
        .db
        .execute_sql(&format!(
            "INSERT INTO aster_forge_system_config (key, value, value_type, requires_restart, \
             is_sensitive, source, visibility, namespace, category, description, updated_at) \
             VALUES ('{PRIMARY_KEY}', 'secret', 'string', false, true, 'custom', 'private', '', \
             '', '', '2026-01-01 00:00:00'), ('{ARRAY_KEY}', '[]', 'string', false, false, \
             'custom', 'private', '', '', '', '2026-01-01 00:00:00')"
        ))
        .await
        .expect("custom rows from before the registry declared the keys");
    for run in ["first seeding", "second seeding"] {
        store.ensure_defaults().await.expect("seed");
        let taken = store.find(PRIMARY_KEY).await.expect("find").expect("row");
        assert_eq!(taken.source, ConfigSource::System, "{run}");
        assert!(
            taken.is_sensitive,
            "a redacted value stays redacted ({run})"
        );
        assert_eq!(taken.value, "secret", "{run}");
    }
    let taken = store.find(PRIMARY_KEY).await.expect("find").expect("row");
    assert_eq!(
        taken.clone().present(|_| {}).value,
        ConfigValue::REDACTED.into()
    );
    let plain = store.find(ARRAY_KEY).await.expect("find").expect("row");
    assert_eq!(plain.source, ConfigSource::System);
    assert!(!plain.is_sensitive);
}

#[tokio::test]
async fn an_invalid_registry_inserts_nothing() {
    let db = memory_db().await;
    let store = store_on(&db, SystemConfigStoreConfig::new(&DUPLICATE_REGISTRY, &[])).await;
    assert!(matches!(
        store.ensure_defaults().await,
        Err(SystemConfigStoreError::InvalidRegistry(_))
    ));
    assert_eq!(store.list_all().await.expect("list"), Vec::new());
}

#[tokio::test]
async fn upsert_keeps_system_metadata_and_writes_custom_rows() {
    let store = sqlite_store().await;
    store.ensure_defaults().await.expect("seed");
    let system = store
        .upsert(SystemConfigUpsert {
            value: "Custom Title",
            visibility: Some(ConfigVisibility::Public),
            updated_by: Some(42),
            ..upsert(PRIMARY_KEY)
        })
        .await
        .expect("system");
    assert_eq!(system.value, "Custom Title");
    assert_eq!(system.updated_by, Some(42));
    assert_eq!(system.source, ConfigSource::System);
    assert_eq!(
        system.visibility,
        ConfigVisibility::Private,
        "a system key keeps the registry's visibility"
    );

    let custom = store
        .upsert(SystemConfigUpsert {
            value: "hello",
            visibility: Some(ConfigVisibility::Public),
            updated_by: Some(7),
            ..upsert("custom_public_banner")
        })
        .await
        .expect("custom");
    assert_eq!(custom.source, ConfigSource::Custom);
    assert_eq!(custom.visibility, ConfigVisibility::Public);
    assert_eq!(custom.value_type, ConfigValueType::String);
    assert!(!custom.is_sensitive);

    let updated = store
        .upsert(SystemConfigUpsert {
            value: "hello again",
            visibility: Some(ConfigVisibility::Authenticated),
            ..upsert("custom_public_banner")
        })
        .await
        .expect("update");
    assert_eq!(updated.id, custom.id);
    assert_eq!(updated.value, "hello again");
    assert_eq!(updated.visibility, ConfigVisibility::Authenticated);
    assert_eq!(updated.updated_by, None);
}

/// D6: a custom key's sensitivity can be added, never cleared; a system key's comes from the
/// registry and an upsert may not set one.
#[tokio::test]
async fn custom_sensitivity_can_only_be_added() {
    let store = sqlite_store().await;
    store.ensure_defaults().await.expect("seed");
    for sensitivity in [
        ConfigSensitivity::Sensitive,
        ConfigSensitivity::NotSensitive,
    ] {
        let error = store
            .upsert(SystemConfigUpsert {
                sensitivity: Some(sensitivity),
                ..upsert(PRIMARY_KEY)
            })
            .await
            .expect_err("system key");
        assert!(matches!(
            error,
            SystemConfigStoreError::SensitivityOnSystemKey { ref key } if key == PRIMARY_KEY
        ));
    }

    let plain = store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::NotSensitive),
            ..upsert("custom.token")
        })
        .await
        .expect("plain custom");
    assert!(!plain.is_sensitive);
    let sensitive = store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert("custom.token")
        })
        .await
        .expect("mark sensitive");
    assert!(sensitive.is_sensitive);
    let kept = store
        .upsert(upsert("custom.token"))
        .await
        .expect("no sensitivity keeps it");
    assert!(kept.is_sensitive);
    let error = store
        .upsert(SystemConfigUpsert {
            value: "changed",
            sensitivity: Some(ConfigSensitivity::NotSensitive),
            ..upsert("custom.token")
        })
        .await
        .expect_err("cannot clear");
    assert!(matches!(
        error,
        SystemConfigStoreError::SensitivityRemoval { ref key } if key == "custom.token"
    ));
    assert_eq!(
        store
            .find("custom.token")
            .await
            .expect("find")
            .expect("row")
            .value,
        "value",
        "a refused upsert changes nothing"
    );
    let new_sensitive = store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert("custom.new")
        })
        .await
        .expect("new sensitive row");
    assert!(new_sensitive.is_sensitive);
}

/// D9: the audience selects the visible custom rows, ordered by key.
#[tokio::test]
async fn visible_custom_rows_follow_the_audience() {
    let store = sqlite_store().await;
    store.ensure_defaults().await.expect("seed");
    for (key, visibility) in [
        ("visible_public", ConfigVisibility::Public),
        ("visible_authenticated", ConfigVisibility::Authenticated),
        ("visible_private", ConfigVisibility::Private),
    ] {
        store
            .upsert(SystemConfigUpsert {
                visibility: Some(visibility),
                ..upsert(key)
            })
            .await
            .expect("custom");
    }
    let keys = |rows: Vec<crate::SystemConfigEntry>| {
        rows.into_iter().map(|row| row.key).collect::<Vec<_>>()
    };
    assert_eq!(
        keys(
            store
                .list_visible_custom(ConfigAudience::Public)
                .await
                .expect("public")
        ),
        ["visible_public"]
    );
    assert_eq!(
        keys(
            store
                .list_visible_custom(ConfigAudience::Authenticated)
                .await
                .expect("authenticated")
        ),
        ["visible_authenticated", "visible_public"]
    );
}

#[tokio::test]
async fn delete_custom_refuses_system_rows_and_reports_missing_keys() {
    let store = sqlite_store().await;
    store.ensure_defaults().await.expect("seed");
    store
        .upsert(upsert("custom_delete_me"))
        .await
        .expect("custom");
    let delete = async |key: &str| {
        transaction::with_transaction(&store.db, async |txn| {
            store.delete_custom_in(txn, key).await
        })
        .await
    };
    assert!(matches!(
        delete(PRIMARY_KEY).await,
        Err(SystemConfigStoreError::SystemKeyDeletionForbidden { ref key }) if key == PRIMARY_KEY
    ));
    assert!(store.find(PRIMARY_KEY).await.expect("find").is_some());
    delete("custom_delete_me").await.expect("delete");
    assert!(
        store
            .find("custom_delete_me")
            .await
            .expect("find")
            .is_none()
    );
    for key in ["custom_delete_me", "missing_custom"] {
        let error = delete(key).await.expect_err("missing");
        assert_eq!(key_not_found(&error), Some(key));
    }
}

#[tokio::test]
async fn pages_follow_the_id_cursor() {
    let store = sqlite_store().await;
    store.ensure_defaults().await.expect("seed");
    let all = store.list_all().await.expect("all");
    assert_eq!(all.len(), 2);
    let first = store
        .list_page(SystemConfigPageRequest {
            limit: 1,
            after_id: None,
        })
        .await
        .expect("first page");
    assert_eq!(first.total, 2);
    assert!(first.has_more);
    assert_eq!(first.items, all[..1]);
    let second = store
        .list_page(SystemConfigPageRequest {
            limit: 1,
            after_id: Some(all[0].id),
        })
        .await
        .expect("second page");
    assert!(!second.has_more);
    assert_eq!(second.items, all[1..]);
    let clamped = store
        .list_page(SystemConfigPageRequest {
            limit: 0,
            after_id: None,
        })
        .await
        .expect("zero is one");
    assert_eq!(clamped.items.len(), 1);
}

/// The inserted row is dated by the store's clock after its insert; a reading no backend stores
/// fails the stamp, and the transaction rolls the insert back.
#[tokio::test]
async fn ensure_system_value_if_missing_dates_the_row_with_the_store_clock() {
    use aster_forge_db::lock::StampError;
    use aster_forge_utils::time::{ManualClock, TimestampProblem};

    let at = Utc.timestamp_opt(1_800_000_000, 123_456_000).unwrap();
    let clock = ManualClock::new(chrono::DateTime::UNIX_EPOCH - chrono::TimeDelta::microseconds(1));
    let db = memory_db().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-config-store-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone())),
    )
    .await
    .expect("the config migrations run");
    let store = SystemConfigStore::connect_with(&ready, CONFIG).expect("the store connects");

    let refused = store
        .ensure_system_value_if_missing(PRIMARY_KEY, "value")
        .await
        .expect_err("a pre-epoch reading");
    assert!(matches!(
        refused,
        SystemConfigStoreError::AfterInsert(StampError::Clock(TimestampProblem::BeforeUnixEpoch))
    ));
    assert!(
        store.find(PRIMARY_KEY).await.expect("find").is_none(),
        "the insert rolled back"
    );

    clock.set(at);
    assert_eq!(
        store
            .ensure_system_value_if_missing(PRIMARY_KEY, "value")
            .await
            .expect("insert"),
        Seeded::Inserted
    );
    let stored = store.find(PRIMARY_KEY).await.expect("find").expect("row");
    assert_eq!(stored.updated_at, at);
}

#[tokio::test]
async fn ensure_system_value_if_missing_inserts_registered_keys_once() {
    let store = sqlite_store().await;
    assert_eq!(
        store
            .ensure_system_value_if_missing(ARRAY_KEY, r#"["https://example.com"]"#)
            .await
            .expect("insert"),
        Seeded::Inserted
    );
    assert_eq!(
        store
            .ensure_system_value_if_missing(ARRAY_KEY, r#"["https://ignored.com"]"#)
            .await
            .expect("present"),
        Seeded::AlreadyPresent
    );
    let stored = store.find(ARRAY_KEY).await.expect("find").expect("row");
    assert_eq!(stored.value, r#"["https://example.com"]"#);
    assert_eq!(stored.value_type, ConfigValueType::StringArray);
    assert!(matches!(
        store
            .ensure_system_value_if_missing("unknown_config_key", "value")
            .await,
        Err(SystemConfigStoreError::UnregisteredSystemKey { ref key }) if key == "unknown_config_key"
    ));
    assert!(
        store
            .find("unknown_config_key")
            .await
            .expect("find")
            .is_none()
    );
}

/// D5: a rewrite changes only the value; `updated_at` and `updated_by` keep the last editor.
#[tokio::test]
async fn rewrites_keep_the_last_editor() {
    let store = sqlite_store().await;
    let edited = store
        .upsert(SystemConfigUpsert {
            value: "a, b",
            updated_by: Some(9),
            ..upsert("custom.list")
        })
        .await
        .expect("custom");
    let rewrite = async |key: &str, to: Option<&str>| {
        transaction::with_transaction(&store.db, async |txn| {
            store
                .rewrite_value_in(txn, key, |_| to.map(str::to_owned))
                .await
        })
        .await
        .expect("rewrite")
    };
    assert!(rewrite("custom.list", Some(r#"["a","b"]"#)).await);
    let rewritten = store.find("custom.list").await.expect("find").expect("row");
    assert_eq!(rewritten.value, r#"["a","b"]"#);
    assert_eq!(rewritten.updated_at, edited.updated_at);
    assert_eq!(rewritten.updated_by, Some(9));
    assert!(
        !rewrite("custom.list", Some(r#"["a","b"]"#)).await,
        "the same value is not a write"
    );
    assert!(!rewrite("custom.list", None).await, "no rewrite");
    assert!(!rewrite("missing", Some("x")).await, "no row");
}

#[tokio::test]
async fn lock_key_in_reports_missing_keys() {
    let store = sqlite_store().await;
    store.ensure_defaults().await.expect("seed");
    let lock = async |key: &str| {
        transaction::with_transaction(&store.db, async |txn| {
            store.lock_key_in(txn, key).await.map(Locked::into_row)
        })
        .await
    };
    let before = store.find(PRIMARY_KEY).await.expect("find").expect("row");
    assert_eq!(
        lock(PRIMARY_KEY).await.expect("locks an existing row"),
        before,
        "the lock returns the row"
    );
    let error = lock("missing_lock_key").await.expect_err("missing");
    assert_eq!(key_not_found(&error), Some("missing_lock_key"));
    assert_eq!(
        store.find(PRIMARY_KEY).await.expect("find"),
        Some(before),
        "the SQLite write lock changes nothing, updated_at included"
    );
}

/// Keys that would break parsing a key back out of an error message: every one is reported as
/// data, exactly.
#[tokio::test]
async fn missing_keys_are_reported_exactly() {
    let store = sqlite_store().await;
    let mut keys = vec![
        "it's".to_owned(),
        "a'b\"c\\d".to_owned(),
        "config key 'nested' not found".to_owned(),
        "  padded  ".to_owned(),
        String::new(),
        "键名-ключ-🔑".to_owned(),
        "k".repeat(128),
    ];
    keys.push("long-key-".repeat(512));
    for key in &keys {
        let error = transaction::with_transaction(&store.db, async |txn| {
            store.lock_key_in(txn, key).await.map(Locked::into_row)
        })
        .await
        .expect_err("missing");
        assert_eq!(key_not_found(&error), Some(key.as_str()), "{key:?}");
    }
}

/// An insert that reports a conflict with no row behind it (here a trigger drops it) is a missing
/// key, not a silent success.
#[tokio::test]
async fn an_upsert_whose_row_vanishes_reports_the_key() {
    let store = sqlite_store().await;
    store
        .db
        .execute_sql(
            "CREATE TRIGGER ignore_insert BEFORE INSERT ON aster_forge_system_config \
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .await
        .expect("trigger");
    for key in [PRIMARY_KEY, "it's a custom key"] {
        let error = store.upsert(upsert(key)).await.expect_err("vanished");
        assert_eq!(key_not_found(&error), Some(key));
    }
}

/// Database failures stay database errors. The driver's text (naming the missing table) is in no
/// `Display`, `Debug` or source (#261).
#[tokio::test]
async fn database_failures_are_database_errors() {
    use std::error::Error as _;
    let store = sqlite_store().await;
    store
        .db
        .execute_sql("DROP TABLE aster_forge_system_config")
        .await
        .expect("drop");
    let errors = [
        store.upsert(upsert("custom")).await.expect_err("upsert"),
        store
            .ensure_system_value_if_missing(PRIMARY_KEY, "value")
            .await
            .expect_err("ensure"),
        store.ensure_defaults().await.expect_err("seed"),
        store.find("custom").await.expect_err("find"),
    ];
    for error in errors {
        assert!(
            matches!(error, SystemConfigStoreError::Database(_)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the system config database operation failed"
        );
        assert!(error.source().is_some());
        let shown = rendered(&error);
        assert!(!shown.contains("aster_forge_system_config"), "{shown}");
    }
}

/// The record presents itself, redacting sensitive values in the API and the audit text.
#[test]
fn entries_present_and_redact() {
    let entry = crate::SystemConfigEntry {
        id: 1,
        key: "custom.banner".to_owned(),
        value: "hello".to_owned(),
        value_type: ConfigValueType::String,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::Custom,
        visibility: ConfigVisibility::Public,
        category: String::new(),
        description: String::new(),
        namespace: String::new(),
        updated_at: Utc.timestamp_opt(1_780_000_000, 0).single().expect("time"),
        updated_by: Some(7),
    };
    let presented = entry.clone().present(|_| panic!("valid storage"));
    assert_eq!(presented.value, ConfigValue::String("hello".to_owned()));
    assert_eq!(presented.updated_by, Some(7));
    let sensitive = crate::SystemConfigEntry {
        is_sensitive: true,
        value: "secret".to_owned(),
        ..entry
    };
    assert_eq!(
        sensitive.clone().present(|_| panic!("not parsed")).value,
        ConfigValue::redacted()
    );
    assert_eq!(
        config_value_audit_string(
            sensitive.value_type,
            sensitive.value,
            sensitive.is_sensitive,
            |_| panic!("not parsed"),
        ),
        ConfigValue::REDACTED
    );
}

/// The store is a `ForgeStore` of the config domain.
#[test]
fn the_store_is_the_config_domain() {
    assert_eq!(<SystemConfigStore as ForgeStore>::DOMAIN, super::DOMAIN);
    assert_eq!(super::DOMAIN.as_str(), "com.astercosm.forge.config");
}

/// Everything the error prints: its `Debug` and the `Display` of every error in its chain.
fn rendered(error: &(dyn std::error::Error + 'static)) -> String {
    let mut shown = format!("{error:?}");
    let mut next = Some(error);
    while let Some(error) = next {
        shown.push('\n');
        shown.push_str(&error.to_string());
        next = error.source();
    }
    shown
}
