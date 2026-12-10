//! Seeding one value and rewriting a stored one: both take a string the store checks with its
//! registry in its own transaction (#613).

use super::*;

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
        ForgeMigrations::new().extend(crate::system::migrations()),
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
    // A key the store's registry does not declare is refused before any statement.
    assert!(matches!(
        store.ensure_system_value_if_missing("unknown_config_key", "value").await,
        Err(SystemConfigStoreError::UnregisteredSystemKey { ref key }) if key == "unknown_config_key"
    ));
    // A value the registry refuses is an error, and nothing is written (#613).
    let error = store
        .ensure_system_value_if_missing(ARRAY_KEY, "a, b")
        .await;
    assert!(
        matches!(&error, Err(SystemConfigStoreError::RefusedValue(_))),
        "{error:?}"
    );
    assert_eq!(
        store
            .find(ARRAY_KEY)
            .await
            .expect("find")
            .expect("row")
            .value,
        r#"["https://example.com"]"#
    );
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
    // A legacy form the write check refuses today, as an older release stored it.
    let legacy = StorageValue::Registered(CheckedValue::new(
        REGISTRY.id(),
        1,
        ARRAY_KEY,
        "a, b".to_owned(),
    ));
    let edited = store
        .upsert(SystemConfigUpsert {
            updated_by: Some(9),
            ..upsert(&legacy)
        })
        .await
        .expect("legacy row");
    let rewrite = async |key: &str, to: Option<&str>| {
        transaction::with_transaction(&store.db, async |txn| {
            store
                .rewrite_value_in(txn, key, |_| to.map(ToOwned::to_owned))
                .await
        })
        .await
        .expect("rewrite")
    };
    assert!(rewrite(ARRAY_KEY, Some(r#"["a","b"]"#)).await);
    let rewritten = store.find(ARRAY_KEY).await.expect("find").expect("row");
    assert_eq!(rewritten.value, r#"["a","b"]"#);
    assert_eq!(rewritten.updated_at, edited.updated_at);
    assert_eq!(rewritten.updated_by, Some(9));
    assert!(
        !rewrite(ARRAY_KEY, Some(r#"["a","b"]"#)).await,
        "the same value is not a write"
    );
    assert!(!rewrite(ARRAY_KEY, None).await, "no rewrite");
    assert!(!rewrite(PRIMARY_KEY, Some("[]")).await, "no row");
}

/// A rewrite the store's registry refuses is an error that names the key, and writes nothing
/// (#613): before, the product's closure could only drop the refusal.
#[tokio::test]
async fn a_refused_rewrite_is_an_error_and_writes_nothing() {
    let store = sqlite_store().await;
    store.ensure_defaults().await.expect("seed");
    let before = store.find(ARRAY_KEY).await.expect("find").expect("row");
    let error = transaction::with_transaction(&store.db, async |txn| {
        store
            .rewrite_value_in(txn, ARRAY_KEY, |_| Some("a, b".to_owned()))
            .await
    })
    .await
    .expect_err("not a JSON array");
    let SystemConfigStoreError::RefusedValue(source) = &error else {
        panic!("{error:?}");
    };
    assert!(source.to_string().contains(ARRAY_KEY), "{source}");
    assert!(!source.to_string().contains("a, b"), "{source}");
    assert_eq!(error.to_string(), "the config registry refused the value");
    assert_eq!(
        store.find(ARRAY_KEY).await.expect("find"),
        Some(before),
        "nothing was written"
    );
}

/// A dependency validator that reads another setting: `checked` takes `true` only while `plain`
/// is `on`.
fn requires_plain_on(
    lookup: &dyn crate::system::ConfigValueLookup,
    key: &str,
    value: &str,
) -> crate::Result<()> {
    const PLAIN: ConfigKey<String> = ConfigKey::new("plain", String::new);
    if value == "true" && PLAIN.read(lookup).ok().as_deref() != Some("on") {
        return Err(crate::ConfigCoreError::rejected_value(
            key,
            std::io::Error::other("requires plain=on"),
        ));
    }
    Ok(())
}

crate::define_config_registry! {
    /// One setting a dependency validator checks against another one, and one without.
    static VALIDATED_REGISTRY = [
        ConfigKey::<String>::new("plain", String::new).definition(),
        ConfigKey::<bool>::new("checked", || false)
            .definition()
            .validated_with(requires_plain_on),
    ];
}

/// A single seed is checked in the store's transaction (#613), and reads the stored rows only
/// when the setting has a dependency validator: a setting without one costs no read of the whole
/// table, and one with one is checked against the rows as stored, the seed before it included.
#[tokio::test]
async fn a_seed_reads_the_rows_only_for_a_dependency_validator() {
    use aster_forge_db::DbQueryKind::Select;
    use aster_forge_db::testing::statement_log::{LoggedStatement::Succeeded, StatementLog};

    let log = std::sync::Arc::new(StatementLog::default());
    let handles = aster_forge_db::Database::connect(&aster_forge_db::DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .metrics(log.clone())
    .open()
    .await
    .expect("recorded connection");
    let store = store_on(
        handles.writer(),
        SystemConfigStoreConfig::new(&VALIDATED_REGISTRY, &[]),
    )
    .await;
    let selects = |log: &StatementLog| {
        log.take()
            .into_iter()
            .filter(|statement| *statement == Succeeded(Select))
            .count()
    };

    log.clear();
    assert_eq!(
        store
            .ensure_system_value_if_missing("plain", "off")
            .await
            .expect("seed"),
        Seeded::Inserted
    );
    let plain_selects = selects(&log);

    let refused = store
        .ensure_system_value_if_missing("checked", "true")
        .await
        .expect_err("plain is off");
    assert!(
        matches!(refused, SystemConfigStoreError::RefusedValue(_)),
        "{refused:?}"
    );
    assert_eq!(
        selects(&log),
        plain_selects + 1,
        "the validated setting reads the rows once"
    );
    assert_eq!(store.find("checked").await.expect("find"), None);

    store
        .ensure_system_value_if_missing("checked", "false")
        .await
        .expect("a value the validator takes");
}
