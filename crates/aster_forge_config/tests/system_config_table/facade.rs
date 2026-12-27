//! Round trips, seeding, pages, transactional writes and byte-wise keys through the facade.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A custom row at the column limits round-trips unchanged: a 128-character key of multi-byte
/// characters, a 65 535-byte value (`MySQL`'s `TEXT` limit) with quotes, newlines and non-ASCII
/// text, sensitivity, the authenticated audience and the largest actor id. What the upsert
/// returns equals a fresh read through every read path.
pub(super) async fn facade_round_trip(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    let key: String = "键🔑k".repeat(42) + "ab";
    assert_eq!(key.chars().count(), 128);
    let mut value = String::from("it's \"quoted\"\nline two\t键 🔑 ");
    value.push_str(&"v".repeat(65_535 - value.len()));
    assert_eq!(value.len(), 65_535);
    let written = store
        .upsert(SystemConfigUpsert {
            value: seed_value(&key, &value),
            visibility: Some(ConfigVisibility::Authenticated),
            sensitivity: Some(ConfigSensitivity::Sensitive),
            updated_by: Some(i64::MAX),
        })
        .await
        .expect("upsert at the limits");
    assert_eq!(written.key, key);
    assert_eq!(written.value, value);
    assert_eq!(written.value_type, ConfigValueType::String);
    assert_eq!(written.source, ConfigSource::Custom);
    assert_eq!(written.visibility, ConfigVisibility::Authenticated);
    assert!(written.is_sensitive);
    assert!(!written.requires_restart);
    assert_eq!(written.namespace, "");
    assert_eq!(written.updated_by, Some(i64::MAX));

    let reader = SystemConfigStore::connect(
        &SchemaPreflight::new(
            &second_connection(&database).await,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .require::<SystemConfigStore>()
        .run()
        .await
        .expect("preflight"),
        SEED_CONFIG,
    )
    .expect("reader");
    assert_eq!(
        reader.find(&key).await.expect("find").as_ref(),
        Some(&written)
    );
    assert_eq!(
        reader.list_all().await.expect("list"),
        std::slice::from_ref(&written)
    );
    assert_eq!(
        aster_forge_config::system::AsyncConfigStore::load_all(&reader)
            .await
            .expect("load"),
        std::slice::from_ref(&written)
    );
    assert_eq!(
        reader
            .list_visible_custom(ConfigAudience::Authenticated)
            .await
            .expect("authenticated"),
        std::slice::from_ref(&written)
    );
    assert_eq!(
        reader
            .list_visible_custom(ConfigAudience::Public)
            .await
            .expect("public"),
        Vec::new()
    );
    let locked = with_transaction(&db, async |txn| {
        store
            .lock_key_in(txn, &key)
            .await
            .map(aster_forge_db::lock::Locked::into_row)
    })
    .await
    .expect("lock");
    assert_eq!(locked, written, "the lock returns the stored row");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Custom rows with each visibility, all by actor 7.
async fn seed_custom_rows(store: &SystemConfigStore) {
    for (key, visibility) in [
        ("custom.public", ConfigVisibility::Public),
        ("custom.signed_in", ConfigVisibility::Authenticated),
        ("custom.private", ConfigVisibility::Private),
    ] {
        store
            .upsert(SystemConfigUpsert {
                visibility: Some(visibility),
                updated_by: Some(7),
                ..upsert(&seed_value(key, "value"))
            })
            .await
            .expect("custom row");
    }
}

/// Seeding (with the deprecated-key cleanup), the cursor pages and the audiences.
pub(super) async fn seeding_pages_and_audiences(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store
        .upsert(upsert(&seed_value("retired_key", "old")))
        .await
        .expect("a deprecated row");
    assert_eq!(
        store.ensure_defaults().await.expect("seed"),
        SeedReport {
            inserted: 2,
            deprecated_deleted: 1,
        }
    );
    assert_eq!(
        store
            .ensure_defaults()
            .await
            .expect("seed again changes nothing"),
        SeedReport {
            inserted: 0,
            deprecated_deleted: 0,
        }
    );
    assert_eq!(
        store
            .ensure_system_value_if_missing("site_name", "other")
            .await
            .expect("present"),
        Seeded::AlreadyPresent
    );
    seed_custom_rows(&store).await;
    let keys = |entries: Vec<SystemConfigEntry>| {
        entries
            .into_iter()
            .map(|entry| entry.key)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        keys(
            store
                .list_visible_custom(ConfigAudience::Public)
                .await
                .expect("public")
        ),
        ["custom.public"]
    );
    assert_eq!(
        keys(
            store
                .list_visible_custom(ConfigAudience::Authenticated)
                .await
                .expect("authenticated")
        ),
        ["custom.public", "custom.signed_in"]
    );

    let all = store.list_all().await.expect("list");
    assert_eq!(all.len(), 5);
    // Five rows in pages of two: three pages, the last one ending the listing, each cursor
    // strictly after the previous one.
    let mut cursor: Option<IdCursor> = None;
    let mut paged = Vec::new();
    for (index, (expected_len, expected_more)) in
        [(2, true), (2, true), (1, false)].into_iter().enumerate()
    {
        let page = store
            .list_page(PageLimit::new(2, u64::MAX), cursor.as_ref())
            .await
            .expect("page");
        assert_eq!(page.total, 5);
        assert_eq!(
            (page.items.len(), page.next_cursor.is_some()),
            (expected_len, expected_more),
            "page {index}"
        );
        if let Some(next) = &page.next_cursor {
            assert_eq!(Some(next.id), page.items.last().map(|entry| entry.id));
            assert!(
                cursor.as_ref().is_none_or(|previous| next.id > previous.id),
                "page {index}: the cursor moves forward ({cursor:?} -> {next:?})"
            );
        }
        cursor = page.next_cursor;
        paged.extend(page.items);
    }
    assert_eq!(paged, all, "the pages cover every row once, by id");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The page size is clamped to `1..=SYSTEM_CONFIG_PAGE_MAX_LIMIT` (100): with 102 rows, limits
/// 0, 1, 99, 100, 101 and `u64::MAX` return 1, 1, 99, 100, 100 and 100 rows, and the cursor after
/// a capped page continues with the rest.
pub(super) async fn page_limits_at_the_cap(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    for index in 0..102 {
        store
            .upsert(upsert(&seed_value(
                &format!("custom.page.{index:03}"),
                "value",
            )))
            .await
            .expect("row");
    }
    assert_eq!(SYSTEM_CONFIG_PAGE_MAX_LIMIT, 100);
    for (limit, expected) in [
        (0, 1),
        (1, 1),
        (99, 99),
        (100, 100),
        (101, 100),
        (u64::MAX, 100),
    ] {
        let page = store
            .list_page(PageLimit::new(limit, u64::MAX), None)
            .await
            .expect("page");
        assert_eq!(page.items.len(), expected, "limit {limit}");
        assert_eq!(
            page.limit,
            u64::try_from(expected).unwrap(),
            "limit {limit}"
        );
        assert_eq!(page.total, 102);
        assert!(page.next_cursor.is_some(), "limit {limit}");
    }
    let first = store
        .list_page(PageLimit::new(u64::MAX, u64::MAX), None)
        .await
        .expect("first page");
    let rest = store
        .list_page(
            PageLimit::new(u64::MAX, u64::MAX),
            first.next_cursor.as_ref(),
        )
        .await
        .expect("rest");
    assert_eq!(rest.items.len(), 2);
    assert!(rest.next_cursor.is_none());
    let mut all = first.items;
    all.extend(rest.items);
    assert_eq!(all, store.list_all().await.expect("list"));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A rewrite keeps the last editor, deletes refuse system rows, and every transactional write
/// rolls back with the product's transaction.
pub(super) async fn transactional_writes(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store.ensure_defaults().await.expect("seed");
    seed_custom_rows(&store).await;

    // A rewrite repairs a registered setting, here last edited by actor 7.
    let before = store
        .upsert(SystemConfigUpsert {
            updated_by: Some(7),
            ..upsert(&seed_value("site_name", "value"))
        })
        .await
        .expect("an edited system row");
    let rewritten = with_transaction(&db, async |txn| {
        store
            .rewrite_value_in(txn, "site_name", |value| Some(value.to_uppercase()))
            .await
    })
    .await
    .expect("rewrite");
    assert_eq!(rewritten, ValueRewrite::Rewritten);
    let after = store.find("site_name").await.expect("find").expect("row");
    assert_eq!(after.value, "VALUE");
    assert_eq!(
        (after.updated_at, after.updated_by),
        (before.updated_at, before.updated_by),
        "a rewrite keeps the last editor"
    );

    // Every transactional write rolls back with the product's transaction.
    let snapshot = store.list_all().await.expect("list");
    let txn = transaction::begin_write(&db).await.expect("begin");
    store
        .upsert_in(&txn, upsert(&seed_value("custom.new", "inserted")))
        .await
        .expect("insert");
    store
        .upsert_in(&txn, upsert(&seed_value("site_name", "updated")))
        .await
        .expect("update");
    store
        .delete_custom_in(&txn, "custom.private")
        .await
        .expect("delete");
    assert_eq!(
        store
            .rewrite_value_in(&txn, "site_secret", |_| { Some("rewritten".to_owned()) })
            .await
            .expect("rewrite"),
        ValueRewrite::Rewritten
    );
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(store.list_all().await.expect("list"), snapshot);

    with_transaction(&db, async |txn| {
        store.delete_custom_in(txn, "custom.private").await
    })
    .await
    .expect("delete");
    let error = with_transaction(&db, async |txn| {
        store.delete_custom_in(txn, "site_name").await
    })
    .await
    .expect_err("system rows stay");
    assert!(
        matches!(&error, SystemConfigStoreError::SystemKeyDeletionForbidden { key } if key == "site_name"),
        "{error:?}"
    );
    assert_eq!(store.find("custom.private").await.expect("find"), None);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `ensure_system_value_if_missing_in` commits or rolls back with the caller's transaction on
/// every backend: the row is visible inside `txn`, rolled back with it, and a second ensure in
/// the same transaction changes nothing.
pub(super) async fn ensure_system_value_if_missing_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    store.ensure_defaults().await.expect("seed");
    store
        .delete_any("site_secret")
        .await
        .expect("remove target");
    let snapshot = store.list_all().await.expect("list");

    let txn = transaction::begin_write(&db).await.expect("begin");
    assert_eq!(
        store
            .ensure_system_value_if_missing_in(&txn, "site_secret", "ensured")
            .await
            .expect("insert"),
        Seeded::Inserted
    );
    assert_eq!(
        store
            .find_in(&txn, "site_secret")
            .await
            .expect("find")
            .map(|row| row.value),
        Some("ensured".to_owned()),
        "the caller's transaction sees the ensured row"
    );
    assert_eq!(
        store
            .ensure_system_value_if_missing_in(&txn, "site_secret", "other")
            .await
            .expect("present"),
        Seeded::AlreadyPresent
    );
    assert_eq!(
        store
            .find_in(&txn, "site_secret")
            .await
            .expect("find")
            .map(|row| row.value),
        Some("ensured".to_owned()),
        "a second ensure changes nothing"
    );
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(store.list_all().await.expect("list"), snapshot);
    assert!(store.find("site_secret").await.expect("find").is_none());

    let committed = with_transaction(&db, async |txn| {
        store
            .ensure_system_value_if_missing_in(txn, "site_secret", "ensured")
            .await
    })
    .await
    .expect("commit");
    assert_eq!(committed, Seeded::Inserted);
    assert_eq!(
        store
            .find("site_secret")
            .await
            .expect("find")
            .map(|row| row.value),
        Some("ensured".to_owned())
    );

    // An unknown key writes nothing in the caller's transaction.
    let error = with_transaction(&db, async |txn| {
        store
            .ensure_system_value_if_missing_in(txn, "unknown_config_key", "value")
            .await
    })
    .await
    .expect_err("unregistered key");
    assert!(
        matches!(&error, SystemConfigStoreError::UnregisteredSystemKey { key } if key == "unknown_config_key"),
        "{error:?}"
    );
    assert_eq!(store.list_all().await.expect("list").len(), 2);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Keys compare byte for byte on every backend (`utf8mb4_0900_bin` on `MySQL`): keys that differ
/// only in case or accent are distinct rows, each written, seeded, locked, rewritten and deleted
/// on its own.
pub(super) async fn keys_compare_byte_for_byte(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    let upper = store
        .upsert(SystemConfigUpsert {
            visibility: Some(ConfigVisibility::Public),
            updated_by: Some(42),
            ..upsert(&seed_value("SITE_NAME", "operator value"))
        })
        .await
        .expect("an uppercase custom row");
    assert_eq!(
        store.ensure_defaults().await.expect("seed"),
        SeedReport {
            inserted: 2,
            deprecated_deleted: 0,
        },
        "the registry key is not the uppercase row"
    );
    let seeded = store
        .find("site_name")
        .await
        .expect("find")
        .expect("seeded");
    assert_eq!(seeded.value, "Aster");
    assert_eq!(seeded.source, ConfigSource::System);
    assert_ne!(seeded.id, upper.id);
    let mut rows = Vec::new();
    for key in ["Foo", "foo", "FOO", "föo", "foo "] {
        rows.push(
            store
                .upsert(upsert(&seed_value(key, key)))
                .await
                .expect("distinct row"),
        );
    }
    for row in &rows {
        assert_eq!(row.value, row.key, "each key wrote its own row");
        assert_eq!(
            store.find(&row.key).await.expect("find").as_ref(),
            Some(row)
        );
    }
    // The rewrite of the registered `site_name` leaves the custom `SITE_NAME` alone.
    let rewritten = "rewritten".to_owned();
    with_transaction(&db, async |txn| {
        assert_eq!(store.lock_key_in(txn, "foo").await?.value, "foo");
        assert_eq!(
            store
                .rewrite_value_in(txn, "site_name", |_| Some(rewritten))
                .await?,
            ValueRewrite::Rewritten
        );
        store.delete_custom_in(txn, "FOO").await
    })
    .await
    .expect("one key at a time");
    let values = |key: &'static str| {
        let store = store.clone();
        async move { store.find(key).await.expect("find").map(|row| row.value) }
    };
    assert_eq!(values("site_name").await.as_deref(), Some("rewritten"));
    assert_eq!(values("Foo").await.as_deref(), Some("Foo"));
    assert_eq!(values("foo").await.as_deref(), Some("foo"));
    assert_eq!(values("FOO").await, None);
    assert_eq!(values("föo").await.as_deref(), Some("föo"));
    assert_eq!(values("foo ").await.as_deref(), Some("foo "));
    assert_eq!(store.find("SITE_NAME").await.expect("find"), Some(upper));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A value of 65,535 bytes is stored and read back whole on every backend (a `MySQL` `text`);
/// one byte more is refused as `ValueTooLarge` before it is written, the same on every backend.
pub(super) async fn values_stop_at_the_cap_on_every_backend(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = migrated(&db, SEED_CONFIG).await;
    assert_eq!(SYSTEM_CONFIG_VALUE_MAX_BYTES, 65_535);
    let at_cap = "v".repeat(SYSTEM_CONFIG_VALUE_MAX_BYTES);
    let row = store
        .upsert(upsert(&seed_value("custom.large", &at_cap)))
        .await
        .expect("a value at the cap");
    assert_eq!(row.value.len(), SYSTEM_CONFIG_VALUE_MAX_BYTES);
    assert_eq!(
        store
            .find("custom.large")
            .await
            .expect("find")
            .map(|entry| entry.value),
        Some(at_cap.clone())
    );
    let over = format!("{at_cap}v");
    let error = store
        .upsert(upsert(&seed_value("custom.larger", &over)))
        .await
        .expect_err("one byte over the cap");
    assert!(
        matches!(
            &error,
            SystemConfigStoreError::ValueTooLarge { key, max_bytes: 65_535 } if key == "custom.larger"
        ),
        "{error:?}"
    );
    assert_eq!(store.find("custom.larger").await.expect("find"), None);
    db.close().await.expect("close");
    database.cleanup().await;
}

fn over_the_cap() -> String {
    "v".repeat(SYSTEM_CONFIG_VALUE_MAX_BYTES + 1)
}

aster_forge_config::define_config_registry! {
    /// A registry whose one default is over the value cap.
    static OVERSIZED_REGISTRY: ConfigRegistry<OversizedRegistry> = [OversizedSettings];
}
aster_forge_config::define_config_group! {
    group OversizedSettings: ConfigGroup<OversizedRegistry>;
    const OVERSIZED_SETTING: String = ("oversized", over_the_cap)
        .in_category("site")
        .described("A default over the cap");
}
const OVERSIZED_CONFIG: SystemConfigStoreConfig =
    SystemConfigStoreConfig::new(&OVERSIZED_REGISTRY, &[]);

fn refused_as_too_large(error: &SystemConfigStoreError, expected: &str) -> bool {
    matches!(
        error,
        SystemConfigStoreError::ValueTooLarge { key, max_bytes: 65_535 } if key == expected
    )
}

/// Every write path besides the upsert stops at the cap, on every backend: a rewrite to a longer
/// value leaves the row unchanged, a registry default over the cap is refused as the registry's
/// mistake (`InvalidRegistry`) before the seeding transaction (the table stays empty), and a product's seed over it inserts nothing. A stored
/// value already over the cap (a legacy row; `PostgreSQL` and `SQLite` hold one) that the rewrite
/// leaves unchanged is no rewrite and no error, so startup normalization never fails on it.
pub(super) async fn every_write_path_stops_at_the_cap(backend: Backend) {
    let (database, db) = backend.open().await;
    let oversized = migrated(&db, OVERSIZED_CONFIG).await;
    let error = oversized
        .ensure_defaults()
        .await
        .expect_err("a default over the cap");
    // A registry mistake, not a caller's value: never the `ValueTooLarge` products map to a 400.
    assert!(
        matches!(
            &error,
            SystemConfigStoreError::InvalidRegistry(ConfigCoreError::InvalidValue {
                key,
                problem: ConfigValueProblem::TooLarge { max_bytes: 65_535 },
            }) if key == "oversized"
        ),
        "{error:?}"
    );
    assert_eq!(oversized.list_all().await.expect("list"), Vec::new());

    let store = migrated(&db, SEED_CONFIG).await;
    let error = store
        .ensure_system_value_if_missing("site_name", &over_the_cap())
        .await
        .expect_err("a seed over the cap");
    assert!(refused_as_too_large(&error, "site_name"), "{error:?}");
    assert_eq!(store.find("site_name").await.expect("find"), None);

    store.ensure_defaults().await.expect("seed");
    let before = store.find("site_name").await.expect("find").expect("row");
    let error = with_transaction(&db, async |txn| {
        store
            .rewrite_value_in(txn, "site_name", |_| Some(over_the_cap()))
            .await
    })
    .await
    .expect_err("a rewrite over the cap");
    assert!(refused_as_too_large(&error, "site_name"), "{error:?}");
    assert_eq!(
        store.find("site_name").await.expect("find"),
        Some(before),
        "the row is unchanged"
    );

    if db.get_database_backend() != DatabaseBackend::MySql {
        let legacy = over_the_cap();
        db.execute_sql(&format!(
            "UPDATE aster_forge_system_config SET value = '{legacy}' WHERE \"key\" = 'site_name'"
        ))
        .await
        .expect("a stored value over the cap");
        let rewritten = with_transaction(&db, async |txn| {
            store
                .rewrite_value_in(txn, "site_name", |value| Some(value.to_owned()))
                .await
        })
        .await
        .expect("an unchanged value over the cap is no error");
        assert_eq!(rewritten, ValueRewrite::AlreadyStored);
        assert_eq!(
            store
                .find("site_name")
                .await
                .expect("find")
                .map(|entry| entry.value),
            Some(legacy)
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The total and the page come from one snapshot. `list_page` is paused between its count and
/// its page read (`system_config_page.after_count`) while another connection commits a new row;
/// the row is then in neither, and the next cursor agrees with the total. Without the snapshot
/// the page would show the row the total did not count.
pub(super) async fn the_total_and_the_page_share_one_snapshot(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    if db.get_database_backend() == DatabaseBackend::Sqlite {
        // A WAL reader keeps its snapshot while another connection commits.
        db.execute_sql("PRAGMA journal_mode=WAL")
            .await
            .expect("wal");
    }
    let store = migrated(&db, SEED_CONFIG).await;
    for index in 0..3 {
        store
            .upsert(upsert(&seed_value(&format!("custom.snap.{index}"), "v")))
            .await
            .expect("row");
    }
    let before = store.list_all().await.expect("list").len();

    let scenario = Scenario::new();
    let after_count = scenario.arm("system_config_page.after_count").expect("arm");
    let reader = store.clone();
    let page = scenario.spawn("page", async move {
        reader.list_page(PageLimit::new(100, u64::MAX), None).await
    });
    let paused = after_count.reached().await.expect("paused after the count");

    let writer = second_connection(&database).await;
    let second = migrated(&writer, SEED_CONFIG).await;
    let concurrent = second
        .upsert(upsert(&seed_value("custom.snap.concurrent", "v")))
        .await
        .expect("concurrent insert commits");
    paused.release();
    let page = page.join().await.expect("page task").expect("page");

    let total = u64::try_from(before).unwrap();
    assert_eq!(page.total, total, "the total predates the insert");
    assert!(
        page.items.iter().all(|entry| entry.id != concurrent.id),
        "the page predates it too"
    );
    assert_eq!(page.items.len(), before);
    assert!(
        page.next_cursor.is_none(),
        "the next cursor agrees with the total"
    );
    let after = store
        .list_page(PageLimit::new(100, u64::MAX), None)
        .await
        .expect("after");
    assert_eq!(after.total, total + 1, "afterwards both see the row");
    assert_eq!(
        after.items.last().map(|entry| entry.id),
        Some(concurrent.id)
    );
    writer.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
