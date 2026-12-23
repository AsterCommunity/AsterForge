//! Dependency-validator re-validation under the row lock (cross-key TOCTOU): an upsert's
//! caller-side dependency check is only an early check against the caller's lookup, so the
//! store re-checks a dependency-validated key against the rows of its writing transaction on
//! every backend.

use super::*;

/// The dependency validator's own refusal: the two toggles may not both be on.
#[derive(Debug, thiserror::Error)]
#[error("alpha and beta cannot both be on")]
struct BothOn;

fn reject_both_on(
    lookup: &dyn ConfigValueLookup<RevalidationRegistry>,
    key: &str,
    value: &str,
) -> aster_forge_config::Result<()> {
    if value != "true" {
        return Ok(());
    }
    let other = if key == ALPHA_KEY {
        BETA_SETTING.read(lookup)
    } else {
        ALPHA_SETTING.read(lookup)
    };
    if matches!(other, Ok(true)) {
        return Err(ConfigCoreError::rejected_value(key, BothOn));
    }
    Ok(())
}

const ALPHA_KEY: &str = "alpha";
const BETA_KEY: &str = "beta";
const PLAIN_KEY: &str = "plain_text";

aster_forge_config::define_config_registry! {
    /// Two dependency-validated toggles that refuse both on, and a key without a validator.
    static REVALIDATION_REGISTRY: ConfigRegistry<RevalidationRegistry> = [RevalidationSettings];
}
aster_forge_config::define_config_group! {
    group RevalidationSettings: ConfigGroup<RevalidationRegistry>;
    const ALPHA_SETTING: bool = (ALPHA_KEY, || false).validated_with(reject_both_on);
    const BETA_SETTING: bool = (BETA_KEY, || false).validated_with(reject_both_on);
    const PLAIN_SETTING: String = (PLAIN_KEY, String::new);
}
pub(super) const REVALIDATION_CONFIG: SystemConfigStoreConfig =
    SystemConfigStoreConfig::new(&REVALIDATION_REGISTRY, &[]);

/// The store's rows as a lookup, for pre-normalizing values against a snapshot.
async fn snapshot(store: &SystemConfigStore) -> SyncConfigSnapshot<RevalidationRegistry> {
    SyncConfigSnapshot::from_configs(store.list_all().await.expect("list"))
}

/// `value` under `key`, checked through the registry against `lookup` (the caller's early
/// check).
fn pre_checked(
    lookup: &SyncConfigSnapshot<RevalidationRegistry>,
    key: &str,
    value: &str,
) -> StorageValue {
    REVALIDATION_REGISTRY
        .value_to_storage_for_key(lookup, key, &ConfigValue::from(value))
        .expect("the registry takes the value against this lookup")
}

async fn stored_value(store: &SystemConfigStore, key: &str) -> Option<String> {
    store.find(key).await.expect("find").map(|row| row.value)
}

/// Resets the declared rows to their defaults (both toggles off, empty text).
async fn reset(store: &SystemConfigStore) {
    let lookup = snapshot(store).await;
    for (key, value) in [(ALPHA_KEY, "false"), (BETA_KEY, "false"), (PLAIN_KEY, "")] {
        let value = pre_checked(&lookup, key, value);
        store.upsert(upsert(&value)).await.expect("reset row");
    }
}

/// Runs the dependency re-validation scenarios on a migrated store.
pub(super) async fn revalidation(db: &DatabaseConnection, store: &SystemConfigStore) {
    dependency_lock_id_collisions_are_retryable(db, store).await;
    store.ensure_defaults().await.expect("seed");
    two_writes_passing_one_old_snapshot_cannot_commit_a_forbidden_combination(store).await;
    an_inserted_dependency_key_is_revalidated_against_existing_rows(store).await;
    a_refusal_inside_an_outer_transaction_rolls_the_transaction_back(db, store).await;
    valid_combinations_and_unvalidated_keys_still_write(store).await;
    defaults_and_custom_deletion_during_an_upgrade(db).await;
}

/// Explicit ids leave the `PostgreSQL` identity sequence behind. Both attempts to create the
/// lock row conflict on its id, not its name; the next transaction gets a free id.
async fn dependency_lock_id_collisions_are_retryable(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    if db.get_database_backend() != DatabaseBackend::Postgres {
        return;
    }
    db.execute_sql(
        "INSERT INTO aster_forge_system_config_lock (id, name) VALUES (1, 'other1'), (2, 'other2')",
    )
    .await
    .expect("leave two conflicting ids ahead of the sequence");
    let error = store
        .ensure_defaults()
        .await
        .expect_err("both lock inserts conflict");
    let SystemConfigStoreError::Database(error) = error else {
        panic!("expected a database conflict, got {error:?}");
    };
    assert_eq!(
        error.database_error_kind(),
        Some(aster_forge_db::DatabaseErrorKind::SerializationFailure)
    );
    assert!(error.is_retryable(), "{error:?}");
    assert_eq!(
        store.list_all().await.expect("list after conflict"),
        [] as [SystemConfigEntry; 0],
        "a failed dependency lock must leave no configuration rows"
    );
    assert_eq!(
        store
            .ensure_defaults()
            .await
            .expect("retry after the sequence advanced")
            .inserted,
        3
    );
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT id FROM aster_forge_system_config_lock WHERE name = 'dependency_validator'",
        ))
        .await
        .expect("lock row")
        .expect("the retry acquired the lock");
    assert_eq!(row.try_get_by_index::<i64>(0).expect("id"), 3);
}

// The enabled feature requires a delivery service. Both sides enforce the same rule.
aster_forge_config::define_config_registry! {
    static UPGRADE: ConfigRegistry<Upgrade> = [UpgradeSettings];
}
aster_forge_config::define_config_group! {
    group UpgradeSettings: ConfigGroup<Upgrade>;
    const NEW_LABEL: String = ("new_label", String::new);
    const FEATURE: bool = ("feature", || true).validated_with(check_delivery);
    const DELIVERY: bool = ("delivery", || true).validated_with(check_delivery);
}

fn check_delivery(
    lookup: &dyn ConfigValueLookup<Upgrade>,
    key: &str,
    value: &str,
) -> aster_forge_config::Result<()> {
    let refused = if key == FEATURE.key() {
        value == "true" && !matches!(DELIVERY.read(lookup), Ok(true))
    } else {
        value == "false" && !matches!(FEATURE.read(lookup), Ok(false))
    };
    if refused {
        return Err(ConfigCoreError::rejected_value(key, RequiresEnabled));
    }
    Ok(())
}

/// A new registry takes over a custom row before the first seed. Its value differs from its
/// default and appears *after* the missing dependent in registry order.
async fn defaults_and_custom_deletion_during_an_upgrade(db: &DatabaseConnection) {
    let old = migrated(db, SEED_CONFIG).await;
    for (key, value) in [
        (DELIVERY.key(), "false"),
        ("retired", "old"),
        ("Delivery", "other"),
    ] {
        old.upsert(upsert(&seed_value(key, value)))
            .await
            .expect("legacy custom row");
    }
    let store = migrated(db, SystemConfigStoreConfig::new(&UPGRADE, &["retired"])).await;
    let delete = async |key: &str| {
        with_transaction(db, async |txn| store.delete_custom_in(txn, key).await).await
    };
    delete("Delivery")
        .await
        .expect("an unrelated custom key remains deletable");
    assert_eq!(stored_value(&store, "Delivery").await, None);
    assert!(
        matches!(delete(FEATURE.key()).await, Err(SystemConfigStoreError::KeyNotFound { key }) if key == FEATURE.key())
    );
    let before = store.list_all().await.expect("before takeover");
    assert!(
        before
            .iter()
            .any(|row| row.key == DELIVERY.key() && row.source == ConfigSource::Custom)
    );
    assert!(
        matches!(delete(DELIVERY.key()).await, Err(SystemConfigStoreError::SystemKeyDeletionForbidden { key }) if key == DELIVERY.key())
    );
    assert_eq!(
        store.list_all().await.expect("after refused delete"),
        before
    );

    let error = store
        .ensure_defaults()
        .await
        .expect_err("feature default conflicts with the later delivery row");
    assert!(
        matches!(&error, SystemConfigStoreError::RefusedValue(ConfigCoreError::RejectedValue { key, .. }) if key == FEATURE.key()),
        "{error:?}"
    );
    assert_eq!(
        store.list_all().await.expect("after rollback"),
        before,
        "rollback restores the retired key and custom metadata and removes both inserts"
    );

    // Simulate a legacy installation with both switches off. Losing the old custom feature
    // row would silently turn the feature on by default while delivery is still off.
    old.upsert(upsert(&seed_value(FEATURE.key(), "false")))
        .await
        .expect("legacy feature override");
    assert!(
        matches!(delete(FEATURE.key()).await, Err(SystemConfigStoreError::SystemKeyDeletionForbidden { key }) if key == FEATURE.key())
    );
    let snapshot =
        SyncConfigSnapshot::from_configs(store.list_all().await.expect("after delete refusal"));
    assert!(!FEATURE.read(&snapshot).expect("feature override"));
    assert!(!DELIVERY.read(&snapshot).expect("service override"));

    compatible_defaults_preserve_the_override(db, &store, &old).await;
}

/// A missing delivery setting now has a compatible default. After adoption even a store
/// whose registry does not know these settings must respect their stored system source.
async fn compatible_defaults_preserve_the_override(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
    old: &SystemConfigStore,
) {
    store
        .delete_any(DELIVERY.key())
        .await
        .expect("simulate a missing service setting");
    assert_eq!(
        store.ensure_defaults().await.expect("compatible mix"),
        SeedReport {
            inserted: 2,
            deprecated_deleted: 1
        }
    );
    assert_eq!(
        stored_value(store, NEW_LABEL.key()).await.as_deref(),
        Some("")
    );
    assert_eq!(
        stored_value(store, FEATURE.key()).await.as_deref(),
        Some("false")
    );
    assert_eq!(
        store
            .find(FEATURE.key())
            .await
            .expect("find")
            .expect("taken over")
            .source,
        ConfigSource::System
    );
    assert_eq!(
        stored_value(store, DELIVERY.key()).await.as_deref(),
        Some("true")
    );
    let error = with_transaction(db, async |txn| {
        old.delete_custom_in(txn, FEATURE.key()).await
    })
    .await
    .expect_err("the stored source protects the adopted key from an older registry");
    assert!(
        matches!(error, SystemConfigStoreError::SystemKeyDeletionForbidden { key } if key == FEATURE.key())
    );
    assert_eq!(
        store.ensure_defaults().await.expect("idempotent rerun"),
        SeedReport {
            inserted: 0,
            deprecated_deleted: 0
        }
    );
}

/// Two upserts of different dependency-validated keys pre-normalized from the same old snapshot
/// each pass the caller-side check; the first commits and the second's under-lock re-check
/// refuses it. Before the fix the second write succeeded and left the forbidden combination.
async fn two_writes_passing_one_old_snapshot_cannot_commit_a_forbidden_combination(
    store: &SystemConfigStore,
) {
    reset(store).await;
    let old = snapshot(store).await;
    let alpha_on = pre_checked(&old, ALPHA_KEY, "true");
    let beta_on = pre_checked(&old, BETA_KEY, "true");

    let first = store
        .upsert(upsert(&alpha_on))
        .await
        .expect("alpha on while beta is off");
    assert_eq!(first.value, "true");

    let error = store
        .upsert(upsert(&beta_on))
        .await
        .expect_err("the committed alpha=true refuses beta=true");
    let SystemConfigStoreError::RefusedValue(source) = &error else {
        panic!("unexpected {error:?}");
    };
    assert!(source.to_string().contains(BETA_KEY), "{source}");
    assert!(!source.to_string().contains("true"), "{source}");
    assert_eq!(
        stored_value(store, ALPHA_KEY).await.as_deref(),
        Some("true")
    );
    assert_eq!(
        stored_value(store, BETA_KEY).await.as_deref(),
        Some("false"),
        "the refused upsert leaves beta unchanged"
    );
}

/// A dependency-validated key absent from the table takes the insert path; its under-lock
/// re-check reads the existing rows and refuses the insert, which is rolled back.
async fn an_inserted_dependency_key_is_revalidated_against_existing_rows(
    store: &SystemConfigStore,
) {
    reset(store).await;
    store
        .delete_any(BETA_KEY)
        .await
        .expect("delete beta to force the insert path");
    let old = snapshot(store).await;
    let alpha_on = pre_checked(&old, ALPHA_KEY, "true");
    let beta_on = pre_checked(&old, BETA_KEY, "true");

    store
        .upsert(upsert(&alpha_on))
        .await
        .expect("alpha on while beta is absent");
    let error = store
        .upsert(upsert(&beta_on))
        .await
        .expect_err("the insert is refused against the committed alpha=true");
    assert!(
        matches!(error, SystemConfigStoreError::RefusedValue(_)),
        "{error:?}"
    );
    assert_eq!(
        stored_value(store, BETA_KEY).await,
        None,
        "the refused insert rolled back"
    );
    assert_eq!(
        stored_value(store, ALPHA_KEY).await.as_deref(),
        Some("true")
    );

    // Turning alpha off makes the same pre-checked value valid: the insert then succeeds.
    let alpha_off = pre_checked(&snapshot(store).await, ALPHA_KEY, "false");
    store.upsert(upsert(&alpha_off)).await.expect("alpha off");
    store
        .upsert(upsert(&beta_on))
        .await
        .expect("the valid insert writes");
    assert_eq!(stored_value(store, BETA_KEY).await.as_deref(), Some("true"));
}

/// The refusal propagates as the typed error out of the caller's transaction, and the
/// transaction's earlier writes roll back with it.
async fn a_refusal_inside_an_outer_transaction_rolls_the_transaction_back(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    reset(store).await;
    let old = snapshot(store).await;
    let alpha_on = pre_checked(&old, ALPHA_KEY, "true");
    let beta_on = pre_checked(&old, BETA_KEY, "true");
    let custom = REVALIDATION_REGISTRY
        .storage_value(&old, "custom.tx_note", "note")
        .expect("a custom key");

    let error = with_transaction(db, async |txn| {
        store.upsert_in(txn, upsert(&alpha_on)).await?;
        store.upsert_in(txn, upsert(&custom)).await?;
        store.upsert_in(txn, upsert(&beta_on)).await
    })
    .await
    .expect_err("the second dependency write is refused inside the transaction");
    assert!(
        matches!(error, SystemConfigStoreError::RefusedValue(_)),
        "{error:?}"
    );
    assert_eq!(
        stored_value(store, "custom.tx_note").await,
        None,
        "the earlier write rolled back with the refusal"
    );
    assert_eq!(
        stored_value(store, ALPHA_KEY).await.as_deref(),
        Some("false"),
        "the earlier dependency write rolled back too"
    );
    assert_eq!(
        stored_value(store, BETA_KEY).await.as_deref(),
        Some("false")
    );
}

/// Valid combinations still write, and the write path of keys without a dependency validator
/// (plain settings, custom keys and their sensitivity rules) is unchanged.
async fn valid_combinations_and_unvalidated_keys_still_write(store: &SystemConfigStore) {
    reset(store).await;
    let alpha_on = pre_checked(&snapshot(store).await, ALPHA_KEY, "true");
    store
        .upsert(upsert(&alpha_on))
        .await
        .expect("alpha on with beta off");
    let alpha_off = pre_checked(&snapshot(store).await, ALPHA_KEY, "false");
    store.upsert(upsert(&alpha_off)).await.expect("alpha off");
    let beta_on = pre_checked(&snapshot(store).await, BETA_KEY, "true");
    store
        .upsert(upsert(&beta_on))
        .await
        .expect("beta on with alpha off");
    assert_eq!(stored_value(store, BETA_KEY).await.as_deref(), Some("true"));

    let lookup = snapshot(store).await;
    let plain = pre_checked(&lookup, PLAIN_KEY, "text");
    assert_eq!(
        store
            .upsert(upsert(&plain))
            .await
            .expect("plain key without a validator")
            .value,
        "text"
    );

    let custom = REVALIDATION_REGISTRY
        .storage_value(&lookup, "custom.revalidation", "note")
        .expect("a custom key");
    let sensitive = store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert(&custom)
        })
        .await
        .expect("custom sensitivity");
    assert!(sensitive.is_sensitive);
    let error = store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert(&plain)
        })
        .await
        .expect_err("system keys take the registry's sensitivity");
    assert!(
        matches!(error, SystemConfigStoreError::SensitivityOnSystemKey { ref key } if key == PLAIN_KEY),
        "{error:?}"
    );
}

/// Two transactions upsert different dependency-validated keys concurrently: the first pauses
/// while holding the shared dependency-row lock, the second must wait on that lock instead of
/// validating against the rows before the first commits, and after the release it sees the
/// committed `alpha=true` and `beta=true` is refused. Without the shared lock both would pass
/// and commit the forbidden combination on `PostgreSQL` and `MySQL` (READ COMMITTED).
#[cfg(feature = "database-container-tests")]
pub(super) async fn concurrent_dependency_writes_are_serialized(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let store = migrated(&db, REVALIDATION_CONFIG).await;
    store.ensure_defaults().await.expect("seed");
    reset(&store).await;
    let old = snapshot(&store).await;
    let alpha_on = pre_checked(&old, ALPHA_KEY, "true");
    let beta_on = pre_checked(&old, BETA_KEY, "true");
    let second = second_connection(&database).await;
    let session = Session::of(&second)
        .await
        .expect("session")
        .expect("a server session to observe");

    let scenario = Scenario::new();
    let after_dependency_lock = scenario
        .arm("system_config_upsert.after_dependency_lock")
        .expect("arm the dependency-lock boundary");
    let first = store.clone();
    let operation = scenario.spawn(
        "alpha",
        async move { first.upsert(upsert(&alpha_on)).await },
    );
    let paused = after_dependency_lock
        .reached()
        .await
        .expect("the first upsert holds the dependency-row lock");
    let contender_store = store.clone();
    let contender_db = second.clone();
    let mut contender = tokio::spawn(async move {
        with_transaction(&contender_db, async |txn| {
            contender_store.upsert_in(txn, upsert(&beta_on)).await
        })
        .await
    });
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut contender,
        "the concurrent dependency-validated upsert must wait for the dependency row",
    )
    .await;
    paused.release();
    let first_result = operation.join().await.expect("first task");
    assert_eq!(first_result.expect("alpha commits").value, "true");
    let error = tokio::time::timeout(COORDINATION_TIMEOUT, contender)
        .await
        .expect("the contender finishes after the release")
        .expect("contender task")
        .expect_err("the committed alpha=true refuses beta=true");
    assert!(
        matches!(error, SystemConfigStoreError::RefusedValue(_)),
        "unexpected {error:?}"
    );
    assert_eq!(
        stored_value(&store, ALPHA_KEY).await.as_deref(),
        Some("true")
    );
    assert_eq!(
        stored_value(&store, BETA_KEY).await.as_deref(),
        Some("false"),
        "the refused concurrent write leaves beta unchanged"
    );
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Two transactions upsert different dependency-validated keys on an empty store: the first
/// creates the dependency-lock row and pauses holding it, the second waits on that row creation
/// or its lock, and after the release it sees the first committed value and is refused. This
/// covers the first-use row-creation edge (no seeded rows and no lock row yet).
#[cfg(feature = "database-container-tests")]
pub(super) async fn concurrent_first_dependency_writes_create_the_lock_row_once(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let store = migrated(&db, REVALIDATION_CONFIG).await;
    let old = snapshot(&store).await;
    let alpha_on = pre_checked(&old, ALPHA_KEY, "true");
    let beta_on = pre_checked(&old, BETA_KEY, "true");
    let second = second_connection(&database).await;
    let session = Session::of(&second)
        .await
        .expect("session")
        .expect("a server session to observe");

    let scenario = Scenario::new();
    let after_dependency_lock = scenario
        .arm("system_config_upsert.after_dependency_lock")
        .expect("arm the dependency-lock boundary");
    let first = store.clone();
    let operation = scenario.spawn(
        "alpha",
        async move { first.upsert(upsert(&alpha_on)).await },
    );
    let paused = after_dependency_lock
        .reached()
        .await
        .expect("the first upsert created and holds the dependency-row lock");
    let contender_store = store.clone();
    let contender_db = second.clone();
    let mut contender = tokio::spawn(async move {
        with_transaction(&contender_db, async |txn| {
            contender_store.upsert_in(txn, upsert(&beta_on)).await
        })
        .await
    });
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut contender,
        "the concurrent upsert must wait for the dependency row being created",
    )
    .await;
    paused.release();
    let first_result = operation.join().await.expect("first task");
    assert_eq!(first_result.expect("alpha commits").value, "true");
    let error = tokio::time::timeout(COORDINATION_TIMEOUT, contender)
        .await
        .expect("the contender finishes after the release")
        .expect("contender task")
        .expect_err("the committed alpha=true refuses beta=true");
    assert!(
        matches!(error, SystemConfigStoreError::RefusedValue(_)),
        "unexpected {error:?}"
    );
    assert_eq!(
        stored_value(&store, ALPHA_KEY).await.as_deref(),
        Some("true")
    );
    assert_eq!(
        stored_value(&store, BETA_KEY).await,
        None,
        "the refused concurrent insert leaves no beta row"
    );
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `lock_key_in` on a dependency-validated key takes the shared dependency lock first: an
/// upsert of a different validated key on another connection waits on that lock. Without it the
/// two take the row lock and the dependency lock in opposite orders and can deadlock.
#[cfg(feature = "database-container-tests")]
pub(super) async fn lock_key_in_takes_the_dependency_lock_for_validated_keys(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, REVALIDATION_CONFIG).await;
    store.ensure_defaults().await.expect("seed");
    reset(&store).await;
    let second = second_connection(&database).await;
    let session = Session::of(&second)
        .await
        .expect("session")
        .expect("a server session to observe");
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let holder_store = store.clone();
    let holder_db = db.clone();
    let holder = tokio::spawn(async move {
        with_transaction(&holder_db, async |txn| {
            let locked = holder_store.lock_key_in(txn, ALPHA_KEY).await?;
            locked_tx.send(()).expect("the test waits for the lock");
            release_rx.await.expect("the test releases the holder");
            drop(locked);
            Ok::<(), SystemConfigStoreError>(())
        })
        .await
    });
    locked_rx.await.expect("the holder locked alpha");
    let old = snapshot(&store).await;
    let beta_off = pre_checked(&old, BETA_KEY, "false");
    let contender_store = store.clone();
    let contender_db = second.clone();
    let mut contender = tokio::spawn(async move {
        with_transaction(&contender_db, async |txn| {
            contender_store.upsert_in(txn, upsert(&beta_off)).await
        })
        .await
    });
    wait_for_lock_waiter(
        &db,
        &[session],
        &mut contender,
        "an upsert on another dependency key must wait for lock_key_in's dependency lock",
    )
    .await;
    release_tx.send(()).expect("release the holder");
    holder.await.expect("holder task").expect("holder commits");
    let entry = tokio::time::timeout(COORDINATION_TIMEOUT, contender)
        .await
        .expect("the contender finishes after the release")
        .expect("contender task")
        .expect("beta writes after the dependency lock is released");
    assert_eq!(entry.value, "false");
    missing_target_keeps_only_the_dependency_lock(&db, &second, &store).await;
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// On the servers a miss cannot lock the target row. The dependency row must still exclude a
/// different validated key, but must not block unrelated custom upserts or deletes.
#[cfg(feature = "database-container-tests")]
async fn missing_target_keeps_only_the_dependency_lock(
    db: &DatabaseConnection,
    second: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    store.delete_any(ALPHA_KEY).await.expect("remove target");
    let old = snapshot(store).await;
    let custom = REVALIDATION_REGISTRY
        .storage_value(&old, "custom.free", "note")
        .expect("custom");
    let beta = pre_checked(&old, BETA_KEY, "true");
    short_lock_waits(second).await.expect("short lock waits");
    let holder = transaction::begin_write(db).await.expect("begin");
    assert!(
        matches!(store.lock_key_in(&holder, ALPHA_KEY).await, Err(SystemConfigStoreError::KeyNotFound { key }) if key == ALPHA_KEY)
    );
    with_transaction(second, async |txn| {
        store.upsert_in(txn, upsert(&custom)).await?;
        store.delete_custom_in(txn, custom.key()).await
    })
    .await
    .expect("custom writes do not enter the dependency lock");
    assert_eq!(
        store.find_in(&holder, custom.key()).await.expect("deleted"),
        None
    );
    assert_contends(
        with_transaction(second, async |txn| {
            store.upsert_in(txn, upsert(&beta)).await
        }),
        |error| {
            let SystemConfigStoreError::Database(error) = error else {
                return None;
            };
            Some(error)
        },
    )
    .await;
    transaction::rollback(holder)
        .await
        .expect("release the dependency lock");
    assert_eq!(
        stored_value(store, BETA_KEY).await.as_deref(),
        Some("false")
    );
    let saved = with_transaction(second, async |txn| {
        store.upsert_in(txn, upsert(&beta)).await
    })
    .await
    .expect("retry after rollback");
    assert_eq!(saved.value, "true");
}
