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
    store.ensure_defaults().await.expect("seed");
    two_writes_passing_one_old_snapshot_cannot_commit_a_forbidden_combination(store).await;
    an_inserted_dependency_key_is_revalidated_against_existing_rows(store).await;
    a_refusal_inside_an_outer_transaction_rolls_the_transaction_back(db, store).await;
    valid_combinations_and_unvalidated_keys_still_write(store).await;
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
        store.upsert_in(txn, upsert(&custom)).await?;
        store.upsert_in(txn, upsert(&alpha_on)).await?;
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
    second.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
