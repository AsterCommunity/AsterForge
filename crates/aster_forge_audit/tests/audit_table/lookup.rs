//! By-key and by-record lookups on every backend: a stored row is found by its idempotency
//! key, and a writer-accepted record is found whether it was stored under its own key or the
//! derived conflict key (#985).

use super::*;

/// `request(action)` with a chosen key and a distinguishing content field.
fn keyed(key: &IdempotencyKey, action: &str, entity_id: i64) -> AuditLogCreate {
    AuditLogCreate {
        idempotency_key: key.clone(),
        entity_id: Some(entity_id),
        ..request(action)
    }
}

pub(super) async fn lookups_find_stored_rows_by_key_and_record(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = clocked(&db).await;
    let taken = key("lookup-taken");
    let free = key("lookup-free");
    let record_a = accepted(vec![(keyed(&taken, "lookup.a", 1), at(1, 0))])
        .await
        .pop()
        .expect("one record");
    let stored_a = store
        .create_many(vec![record_a.clone()])
        .await
        .expect("store a")
        .entries;
    assert_eq!(stored_a, 1);

    let found = store
        .find_by_idempotency_key(&taken)
        .await
        .expect("lookup by key")
        .expect("stored row");
    assert_eq!(found.idempotency_key, taken);
    assert_eq!(found.entity_id, Some(1));
    assert_eq!(found.action, "lookup.a");
    assert_eq!(
        store
            .find_by_idempotency_key(&key("LOOKUP-TAKEN"))
            .await
            .expect("case is a different key"),
        None
    );
    assert_eq!(
        store
            .find_by_idempotency_key(&free)
            .await
            .expect("missing key"),
        None
    );
    assert_eq!(
        store
            .find_record(&record_a)
            .await
            .expect("lookup record")
            .expect("stored record")
            .id,
        found.id
    );

    // The same key with different content was stored under the derived conflict key; the
    // record lookup finds that row, while the key lookup still returns the first owner.
    let record_b = accepted(vec![(keyed(&taken, "lookup.b", 2), at(2, 0))])
        .await
        .pop()
        .expect("one record");
    let outcome = store
        .create_many(vec![record_b.clone()])
        .await
        .expect("replay b");
    assert_eq!((outcome.entries, outcome.key_conflicts), (1, 1));
    assert_eq!(
        store
            .find_by_idempotency_key(&taken)
            .await
            .expect("owner of the key"),
        Some(found)
    );
    let found_b = store
        .find_record(&record_b)
        .await
        .expect("lookup record b")
        .expect("derived-key row");
    assert_ne!(found_b.idempotency_key, taken);
    assert_eq!(found_b.action, "lookup.b");
    assert_eq!(found_b.entity_id, Some(2));

    // A record that was never stored matches neither lookup, and a stored row with the same
    // idempotency key but different content does not match by record.
    let never = accepted(vec![(keyed(&free, "lookup.free", 3), at(3, 0))])
        .await
        .pop()
        .expect("one record");
    assert_eq!(store.find_record(&never).await.expect("lookup"), None);
    let unrelated = accepted(vec![(keyed(&free, "lookup.other", 4), at(4, 0))])
        .await
        .pop()
        .expect("one record");
    store
        .create_many(vec![unrelated])
        .await
        .expect("store other");
    assert_eq!(store.find_record(&never).await.expect("lookup"), None);

    derived_key_chain_is_followed(&store, &db).await;

    db.close().await.expect("close");
    database.cleanup().await;
}

/// A derived key that is itself taken sends the writer to another derivation; the lookup
/// follows the chain and never returns the row holding an intermediate key.
async fn derived_key_chain_is_followed(store: &AuditLogStore, db: &DatabaseConnection) {
    // A derived key that is itself taken sends the writer to another derivation; the lookup
    // follows the chain and never returns the row holding an intermediate key.
    let chain_key = key("lookup-chain");
    let record_a = accepted(vec![(keyed(&chain_key, "lookup.chain.a", 1), at(10, 0))])
        .await
        .pop()
        .expect("one record");
    store.create_many(vec![record_a]).await.expect("store a");
    let record_b = accepted(vec![(keyed(&chain_key, "lookup.chain.b", 2), at(11, 0))])
        .await
        .pop()
        .expect("one record");
    store
        .create_many(vec![record_b.clone()])
        .await
        .expect("store b at the first derived key");
    let first_derived = store
        .find_record(&record_b)
        .await
        .expect("lookup")
        .expect("row at the first derived key");
    assert_eq!(first_derived.action, "lookup.chain.b");
    assert_ne!(first_derived.idempotency_key, chain_key);
    db.execute_sql(&format!(
        "DELETE FROM {TABLE} WHERE id = {}",
        first_derived.id
    ))
    .await
    .expect("free the first derived key");

    let mut occupant = request("lookup.chain.c");
    occupant.idempotency_key = first_derived.idempotency_key.clone();
    let occupant_record = accepted(vec![(occupant, at(12, 0))])
        .await
        .pop()
        .expect("one record");
    store
        .create_many(vec![occupant_record])
        .await
        .expect("occupy the first derived key");
    assert_eq!(
        store.find_record(&record_b).await.expect("lookup"),
        None,
        "the intermediate key holds another request and the next derivation is empty"
    );
    store
        .create_many(vec![record_b.clone()])
        .await
        .expect("store b at the second derived key");
    let second_derived = store
        .find_record(&record_b)
        .await
        .expect("lookup")
        .expect("row at the second derived key");
    assert_eq!(second_derived.action, "lookup.chain.b");
    assert_ne!(second_derived.idempotency_key, chain_key);
    assert_ne!(
        second_derived.idempotency_key,
        first_derived.idempotency_key
    );
    assert_eq!(
        store
            .find_by_idempotency_key(&first_derived.idempotency_key)
            .await
            .expect("lookup occupant")
            .map(|entry| entry.action),
        Some("lookup.chain.c".to_owned())
    );
}
