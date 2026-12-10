//! Reads inside the product's transaction (`find_in`, `list_all_in`) and the test-support
//! delete of any row (`delete_any`).

use super::*;

/// How long a pool read is given to show that it cannot run while a transaction holds `SQLite`'s
/// one connection. It never completes, whatever the bound.
const BLOCKED_READ_BOUND: Duration = Duration::from_millis(200);

/// `find_in` and `list_all_in` read inside the caller's transaction: outside a write they agree
/// with the pool reads, and inside one they see its uncommitted insert, update and delete, which
/// a pool read does not see (`PostgreSQL`, `MySQL`) or cannot even run for while the
/// transaction holds the one connection (`SQLite`, where the in-transaction reads complete).
/// A rollback leaves what the pool reads; a commit leaves what the transaction read last.
pub(super) async fn reads_in_a_transaction_see_its_writes(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store.ensure_defaults().await.expect("seed");
    let kept = store
        .upsert(upsert(&seed_value("custom.kept", "kept")))
        .await
        .expect("custom row");
    store
        .upsert(upsert(&seed_value("custom.gone", "gone")))
        .await
        .expect("custom row");
    let committed = store.list_all().await.expect("list");
    assert_eq!(committed.len(), 4);

    // With nothing written, the transaction reads equal the pool reads.
    let (listed, found, missing) = with_transaction(&db, async |txn| {
        Ok::<_, SystemConfigStoreError>((
            store.list_all_in(txn).await?,
            store.find_in(txn, "custom.kept").await?,
            store.find_in(txn, "custom.missing").await?,
        ))
    })
    .await
    .expect("reads");
    assert_eq!(listed, committed);
    assert_eq!(found.as_ref(), Some(&kept));
    assert_eq!(missing, None);
    assert_eq!(store.find("custom.kept").await.expect("find"), found);

    // Inside a write transaction (`BEGIN IMMEDIATE`, holding `SQLite`'s one connection).
    let txn = transaction::begin_write(&db).await.expect("begin");
    write_and_read_back(&store, &txn, &committed).await;
    if matches!(backend, Backend::Sqlite) {
        assert!(
            tokio::time::timeout(BLOCKED_READ_BOUND, store.find("custom.new"))
                .await
                .is_err(),
            "a pool read waits for the connection the transaction holds"
        );
    } else {
        assert_eq!(store.find("custom.new").await.expect("pool find"), None);
        assert_eq!(store.list_all().await.expect("pool list"), committed);
    }
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(store.list_all().await.expect("list"), committed);
    assert_eq!(store.find("custom.new").await.expect("find"), None);

    // The same writes committed: the pool then reads what the transaction read last.
    let (read_last, inserted_committed) = with_transaction(&db, async |txn| {
        Ok::<_, SystemConfigStoreError>(write_and_read_back(&store, txn, &committed).await)
    })
    .await
    .expect("commit");
    assert_eq!(store.list_all().await.expect("list"), read_last);
    assert_eq!(
        store.find("custom.new").await.expect("find"),
        Some(inserted_committed)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Inserts `custom.new`, updates `site_name` and deletes `custom.gone` in `txn`, asserts that
/// `find_in` and `list_all_in` see exactly those writes on top of `committed`, and returns the
/// listing and the inserted row. Every read is bounded, so a read that waits for the
/// transaction's own connection fails the test instead of hanging it.
async fn write_and_read_back(
    store: &SystemConfigStore,
    txn: &impl transaction::InTransaction,
    committed: &[SystemConfigEntry],
) -> (Vec<SystemConfigEntry>, SystemConfigEntry) {
    let inserted = store
        .upsert_in(txn, upsert(&seed_value("custom.new", "inserted")))
        .await
        .expect("insert");
    let updated = store
        .upsert_in(txn, upsert(&seed_value("site_name", "updated")))
        .await
        .expect("update");
    store
        .delete_custom_in(txn, "custom.gone")
        .await
        .expect("delete");
    let (new, site_name, gone, listed) = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        (
            store.find_in(txn, "custom.new").await.expect("find new"),
            store.find_in(txn, "site_name").await.expect("find updated"),
            store
                .find_in(txn, "custom.gone")
                .await
                .expect("find deleted"),
            store.list_all_in(txn).await.expect("list"),
        )
    })
    .await
    .expect("reads inside the transaction never wait for it");
    assert_eq!(new.as_ref(), Some(&inserted));
    assert_eq!(site_name.as_ref(), Some(&updated));
    assert_eq!(updated.value, "updated");
    assert_eq!(gone, None);
    let mut expected: Vec<SystemConfigEntry> = committed
        .iter()
        .filter(|row| row.key != "custom.gone")
        .map(|row| {
            if row.key == "site_name" {
                updated.clone()
            } else {
                row.clone()
            }
        })
        .collect();
    expected.push(inserted.clone());
    assert_eq!(listed, expected, "by ascending id, the new row last");
    (listed, inserted)
}

/// `delete_any` (feature `test-support`) deletes a system row, which `delete_custom_in`
/// refuses, and a custom row; it matches the key byte for byte, refuses a missing key with
/// `KeyNotFound`, touches no other row, and `ensure_defaults` seeds the deleted system row again.
pub(super) async fn delete_any_removes_any_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store.ensure_defaults().await.expect("seed");
    store
        .upsert(upsert(&seed_value("custom.kept", "kept")))
        .await
        .expect("custom row");
    let before = store.list_all().await.expect("list");

    let refused = with_transaction(&db, async |txn| {
        store.delete_custom_in(txn, "site_name").await
    })
    .await
    .expect_err("production deletes keep system rows");
    assert!(
        matches!(
            refused,
            SystemConfigStoreError::SystemKeyDeletionForbidden { .. }
        ),
        "{refused:?}"
    );
    for key in ["SITE_NAME", "site_name ", "missing"] {
        let error = store.delete_any(key).await.expect_err("no row has the key");
        assert!(
            matches!(&error, SystemConfigStoreError::KeyNotFound { key: missing } if missing == key),
            "{error:?}"
        );
    }
    assert_eq!(store.list_all().await.expect("list"), before);

    store.delete_any("site_name").await.expect("system row");
    assert_eq!(store.find("site_name").await.expect("find"), None);
    let rest: Vec<_> = before
        .iter()
        .filter(|row| row.key != "site_name")
        .cloned()
        .collect();
    assert_eq!(store.list_all().await.expect("list"), rest);
    let again = store
        .delete_any("site_name")
        .await
        .expect_err("already deleted");
    assert!(
        matches!(again, SystemConfigStoreError::KeyNotFound { .. }),
        "{again:?}"
    );

    store.delete_any("custom.kept").await.expect("custom row");
    assert_eq!(store.find("custom.kept").await.expect("find"), None);
    assert_eq!(
        store.ensure_defaults().await.expect("seed"),
        SeedReport {
            inserted: 1,
            deprecated_deleted: 0,
        },
        "the deleted system row is seeded again"
    );
    assert_eq!(
        store
            .find("site_name")
            .await
            .expect("find")
            .map(|row| row.value),
        Some("Aster".to_owned())
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
