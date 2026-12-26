//! Seeding one value and rewriting a stored one: both take a string the store checks with its
//! registry in the store's transaction (#613, #1012).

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
    let store = SystemConfigStore::connect(&ready, CONFIG).expect("the store connects");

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

/// A row ensured inside the caller's transaction commits or rolls back with it, and a refused
/// value leaves nothing for the caller to commit.
#[tokio::test]
async fn ensure_system_value_if_missing_in_shares_the_callers_transaction() {
    let store = sqlite_store().await;
    transaction::with_transaction(&store.db, async |txn| {
        assert_eq!(
            store
                .ensure_system_value_if_missing_in(txn, PRIMARY_KEY, "value")
                .await?,
            Seeded::Inserted
        );
        assert_eq!(
            store.find_in(txn, PRIMARY_KEY).await?.map(|row| row.value),
            Some("value".to_owned()),
            "the caller's transaction sees its own insert"
        );
        assert_eq!(
            store
                .ensure_system_value_if_missing_in(txn, PRIMARY_KEY, "other")
                .await?,
            Seeded::AlreadyPresent
        );
        Ok::<_, SystemConfigStoreError>(())
    })
    .await
    .expect("commit");
    assert_eq!(
        store
            .find(PRIMARY_KEY)
            .await
            .expect("find")
            .expect("row")
            .value,
        "value"
    );

    let txn = transaction::begin_write(&store.db).await.expect("begin");
    assert_eq!(
        store
            .ensure_system_value_if_missing_in(&txn, ARRAY_KEY, r#"["https://example.com"]"#)
            .await
            .expect("insert"),
        Seeded::Inserted
    );
    transaction::rollback(txn).await.expect("rollback");
    assert!(
        store.find(ARRAY_KEY).await.expect("find").is_none(),
        "the insert rolled back with the caller's transaction"
    );

    let refused = transaction::with_transaction(&store.db, async |txn| {
        let unknown = store
            .ensure_system_value_if_missing_in(txn, "unknown_config_key", "value")
            .await
            .expect_err("unregistered key");
        assert!(
            matches!(
                &unknown,
                SystemConfigStoreError::UnregisteredSystemKey { key }
                    if key == "unknown_config_key"
            ),
            "{unknown:?}"
        );
        Err::<(), _>(
            store
                .ensure_system_value_if_missing_in(txn, ARRAY_KEY, "a, b")
                .await
                .expect_err("refused value"),
        )
    })
    .await
    .expect_err("the refused value fails the transaction");
    assert!(
        matches!(&refused, SystemConfigStoreError::RefusedValue(_)),
        "{refused:?}"
    );
    assert!(store.find(ARRAY_KEY).await.expect("find").is_none());
}

/// The dependency validator reads the rows of the caller's transaction, its own uncommitted
/// writes included: the ensured `plain = on` satisfies `checked = true` in one transaction.
#[tokio::test]
async fn ensure_system_value_if_missing_in_checks_against_the_transactions_rows() {
    let log = std::sync::Arc::new(aster_forge_db::testing::statement_log::StatementLog::default());
    let store = recorded_store(&log).await;
    transaction::with_transaction(&store.db, async |txn| {
        assert_eq!(
            store
                .ensure_system_value_if_missing_in(txn, "plain", "on")
                .await?,
            Seeded::Inserted
        );
        assert_eq!(
            store
                .ensure_system_value_if_missing_in(txn, "checked", "true")
                .await?,
            Seeded::Inserted
        );
        Ok::<_, SystemConfigStoreError>(())
    })
    .await
    .expect("the validator reads the row inserted in the same transaction");
    assert_eq!(
        store
            .find("checked")
            .await
            .expect("find")
            .map(|row| row.value),
        Some("true".to_owned())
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
    assert_eq!(
        rewrite(ARRAY_KEY, Some(r#"["a","b"]"#)).await,
        ValueRewrite::Rewritten
    );
    let rewritten = store.find(ARRAY_KEY).await.expect("find").expect("row");
    assert_eq!(rewritten.value, r#"["a","b"]"#);
    assert_eq!(rewritten.updated_at, edited.updated_at);
    assert_eq!(rewritten.updated_by, Some(9));
    assert_eq!(
        rewrite(ARRAY_KEY, Some(r#"["a","b"]"#)).await,
        ValueRewrite::AlreadyStored,
        "the same value is not a write"
    );
    assert_eq!(rewrite(ARRAY_KEY, None).await, ValueRewrite::Declined);
    assert_eq!(rewrite(PRIMARY_KEY, Some("[]")).await, ValueRewrite::NoRow);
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
    lookup: &dyn crate::system::ConfigValueLookup<ValidatedRegistry>,
    key: &str,
    value: &str,
) -> crate::Result<()> {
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
    static VALIDATED_REGISTRY: ConfigRegistry<ValidatedRegistry> = [ValidatedSettings];
}
crate::define_config_group! {
    group ValidatedSettings: ConfigGroup<ValidatedRegistry>;
    const PLAIN: String = ("plain", String::new);
    const CHECKED: bool = ("checked", || false).validated_with(requires_plain_on);
}

/// A store of [`VALIDATED_REGISTRY`] whose statements `log` records.
async fn recorded_store(
    log: &std::sync::Arc<aster_forge_db::testing::statement_log::StatementLog>,
) -> SystemConfigStore {
    let handles = aster_forge_db::DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    }
    .opener()
    .metrics(log.clone())
    .open()
    .await
    .expect("recorded connection");
    store_on(
        handles.writer(),
        SystemConfigStoreConfig::new(&VALIDATED_REGISTRY, &[]),
    )
    .await
}

/// Both batches repair one override and insert one default. On the second pass both repair
/// two rows. A validator adds the dependency lock, never a scan to reconstruct the lookup.
#[tokio::test]
async fn default_revalidation_reuses_locked_rows_without_extra_reads() {
    use aster_forge_db::DbQueryKind::{Insert, Select, Update};
    use aster_forge_db::testing::statement_log::{LoggedStatement::Succeeded, StatementLog};

    let log = std::sync::Arc::new(StatementLog::default());
    let checked = recorded_store(&log).await;
    let plain = store_on(&checked.db, SystemConfigStoreConfig::new(&REGISTRY, &[])).await;
    set_plain(&checked, "on").await;
    plain
        .upsert(upsert(&value(PRIMARY_KEY, "override")))
        .await
        .expect("override");
    for (inserted, lock_step) in [(1, Insert), (0, Select)] {
        log.clear();
        assert_eq!(
            plain.ensure_defaults().await.expect("plain seed").inserted,
            inserted
        );
        let expected = [Succeeded(Update), Succeeded(lock_step)]
            .into_iter()
            .chain(log.take())
            .collect::<Vec<_>>();
        assert_eq!(
            checked
                .ensure_defaults()
                .await
                .expect("validated seed")
                .inserted,
            inserted
        );
        assert_eq!(log.take(), expected, "only the dependency lock is extra");
    }
}

/// A single seed is checked in the store's transaction (#613) and reads the stored rows only
/// when the setting has a dependency validator: the validated seed runs exactly the plain seed's
/// statements after one read of the rows, and its validator sees the rows as stored (a lookup
/// without them would refuse `checked = true`).
#[tokio::test]
async fn a_seed_reads_the_rows_only_for_a_dependency_validator() {
    use aster_forge_db::DbQueryKind::{Insert, Select, Update};
    use aster_forge_db::testing::statement_log::{LoggedStatement::Succeeded, StatementLog};

    let log = std::sync::Arc::new(StatementLog::default());
    let store = recorded_store(&log).await;

    log.clear();
    assert_eq!(
        store
            .ensure_system_value_if_missing("plain", "on")
            .await
            .expect("seed"),
        Seeded::Inserted
    );
    let plain = log.take();

    assert_eq!(
        store
            .ensure_system_value_if_missing("checked", "true")
            .await
            .expect("plain is on in the stored rows"),
        Seeded::Inserted
    );
    let checked = log.take();
    // The first dependency-validated write locks the dependency row: SQLite's touch is an
    // UPDATE that finds nothing, the insert creates the row and holds its lock, then the rows
    // are read for the validator, then the plain seed's statements run.
    let expected: Vec<_> = [Succeeded(Update), Succeeded(Insert), Succeeded(Select)]
        .into_iter()
        .chain(plain)
        .collect();
    assert_eq!(
        checked, expected,
        "lock the dependency row, one read of the rows, then the plain seed's statements"
    );
    assert_eq!(
        store
            .find("checked")
            .await
            .expect("find")
            .map(|row| row.value),
        Some("true".to_owned())
    );
}

/// A seed the validator refuses against the stored rows writes nothing.
#[tokio::test]
async fn a_seed_the_stored_rows_refuse_writes_nothing() {
    let log = std::sync::Arc::new(aster_forge_db::testing::statement_log::StatementLog::default());
    let store = recorded_store(&log).await;
    store
        .ensure_system_value_if_missing("plain", "off")
        .await
        .expect("seed");
    let refused = store
        .ensure_system_value_if_missing("checked", "true")
        .await
        .expect_err("plain is off");
    assert!(
        matches!(refused, SystemConfigStoreError::RefusedValue(_)),
        "{refused:?}"
    );
    assert_eq!(store.find("checked").await.expect("find"), None);
    store
        .ensure_system_value_if_missing("checked", "false")
        .await
        .expect("a value the validator takes");
}

/// A validated rewrite takes the dependency lock before looking for its target, but neither
/// early return has a candidate value that would justify reading the other settings.
#[tokio::test]
async fn a_validated_rewrite_locks_before_a_miss_or_decline_without_scanning() {
    use aster_forge_db::DbQueryKind::{Insert, Select, Update};
    use aster_forge_db::testing::statement_log::{LoggedStatement::Succeeded, StatementLog};

    let log = std::sync::Arc::new(StatementLog::default());
    let store = recorded_store(&log).await;
    let decline = async || {
        log.clear();
        transaction::with_transaction(&store.db, async |txn| {
            store.rewrite_value_in(txn, CHECKED.key(), |_| None).await
        })
        .await
        .expect("no rewrite")
    };
    assert_eq!(decline().await, ValueRewrite::NoRow);
    assert_eq!(
        log.take(),
        [Succeeded(Update), Succeeded(Insert), Succeeded(Update)],
        "create the dependency lock before touching the absent target"
    );
    store.ensure_defaults().await.expect("seed the target");
    assert_eq!(decline().await, ValueRewrite::Declined);
    assert_eq!(
        log.take(),
        [
            Succeeded(Update),
            Succeeded(Select),
            Succeeded(Update),
            Succeeded(Select)
        ],
        "only the two existing rows are locked and read"
    );
}

/// A rewrite of a setting with a dependency validator is checked against the rows of its
/// transaction: taken while `plain` is `on`, refused (and nothing written) once it is `off`.
#[tokio::test]
async fn a_rewrite_is_checked_against_the_rows_of_its_transaction() {
    let log = std::sync::Arc::new(aster_forge_db::testing::statement_log::StatementLog::default());
    let store = recorded_store(&log).await;
    for (key, value) in [("plain", "on"), ("checked", "false")] {
        store
            .ensure_system_value_if_missing(key, value)
            .await
            .expect("seed");
    }
    let rewrite = async |to: &'static str| {
        transaction::with_transaction(&store.db, async |txn| {
            store
                .rewrite_value_in(txn, "checked", |_| Some(to.to_owned()))
                .await
        })
        .await
    };
    assert_eq!(
        rewrite("true").await.expect("plain is on"),
        ValueRewrite::Rewritten
    );
    set_plain(&store, "off").await;
    // A one-sided rule does not run in reverse. Metadata repair is not a startup audit of
    // existing data either: the product can still repair the old value with a rewrite.
    assert_eq!(
        store
            .ensure_defaults()
            .await
            .expect("metadata only")
            .inserted,
        0
    );
    assert_eq!(
        store
            .find("checked")
            .await
            .expect("find")
            .expect("preserved")
            .value,
        "true"
    );
    assert_eq!(
        rewrite("false").await.expect("false needs nothing"),
        ValueRewrite::Rewritten,
        "false is always taken"
    );
    assert!(
        rewrite("true")
            .await
            .is_err_and(|error| matches!(error, SystemConfigStoreError::RefusedValue(_)))
    );
    assert_eq!(
        store
            .find("checked")
            .await
            .expect("find")
            .map(|row| row.value),
        Some("false".to_owned()),
        "the refused rewrite wrote nothing"
    );
}

/// Stores `plain = value` through the store's own write entry.
async fn set_plain(store: &SystemConfigStore, value: &str) {
    let lookup = VALIDATED_REGISTRY.lookup(HashMap::<String, String>::new());
    store
        .upsert(SystemConfigUpsert {
            value: VALIDATED_REGISTRY
                .storage_value(&lookup, "plain", value)
                .expect("plain takes any text"),
            visibility: None,
            sensitivity: None,
            updated_by: None,
        })
        .await
        .expect("set plain");
}

/// An upsert re-validates a dependency-validated key against the rows of its transaction with
/// exactly one full-row read, and a key without a dependency validator runs the same statements
/// as a custom key (no extra read).
#[tokio::test]
async fn an_upsert_reads_the_rows_only_for_a_dependency_validator() {
    use aster_forge_db::DbQueryKind::{Select, Update};
    use aster_forge_db::testing::statement_log::{LoggedStatement::Succeeded, StatementLog};

    let log = std::sync::Arc::new(StatementLog::default());
    let store = recorded_store(&log).await;
    store.ensure_defaults().await.expect("seed");
    let lookup = VALIDATED_REGISTRY.lookup(HashMap::<String, String>::new());
    let custom = VALIDATED_REGISTRY
        .storage_value(&lookup, "custom.key", "v1")
        .expect("a custom key");
    store.upsert(upsert(&custom)).await.expect("custom row");

    log.clear();
    let custom_v2 = VALIDATED_REGISTRY
        .storage_value(&lookup, "custom.key", "v2")
        .expect("a custom key");
    store
        .upsert(upsert(&custom_v2))
        .await
        .expect("custom upsert");
    let unvalidated = log.take();

    let plain = VALIDATED_REGISTRY
        .storage_value(&lookup, "plain", "on")
        .expect("plain");
    store.upsert(upsert(&plain)).await.expect("plain upsert");
    let plain_statements = log.take();

    let checked = VALIDATED_REGISTRY
        .storage_value(&lookup, "checked", "false")
        .expect("checked");
    store
        .upsert(upsert(&checked))
        .await
        .expect("checked upsert");
    let checked_statements = log.take();

    assert_eq!(
        plain_statements, unvalidated,
        "a key without a dependency validator runs the same statements as a custom key"
    );
    // The validated upsert locks the existing dependency row first (SQLite's touch is an UPDATE
    // plus the read under it), then runs the plain upsert's statements with one full-row read
    // for the validator after the target row is locked. The plain upsert is the insert attempt,
    // the target row lock (UPDATE and read), and the update.
    let mut expected = vec![Succeeded(Update), Succeeded(Select)];
    expected.extend(plain_statements.iter().copied().take(3));
    expected.push(Succeeded(Select));
    expected.extend(plain_statements.iter().copied().skip(3));
    assert_eq!(
        checked_statements, expected,
        "the dependency-row lock, then the plain upsert with one read of the rows: \
         {checked_statements:?}"
    );
}
