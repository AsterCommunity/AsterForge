//! The system config table through its public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). Tables are created only by this
//! crate's migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the config set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, seeding, pages, audiences, rewrites, deletes
//!   and rollbacks; keys compared byte for byte on every backend.
//! - **Locks (#172 D3)**: a second holder of a key's lock, on another connection (a second pool
//!   on the same file for `SQLite`), waits until the first commits and then reads what it
//!   committed; with a short lock wait it fails with a retryable lock timeout instead.
//! - **Write boundary**: a product service validates, encodes, writes and audits in one
//!   transaction, then updates its snapshot and publishes the reload; every failure before the
//!   commit leaves the table, the snapshot, the audit and the notifications unchanged.
//! - **Adoption** of the legacy `system_config` table (`adoption`).
//! - **Schema snapshot** of the released entries.

#[path = "system_config_table/adoption.rs"]
mod adoption;
mod common;
#[cfg(feature = "database-container-tests")]
#[path = "system_config_table/inserted_rows.rs"]
mod inserted_rows;
#[cfg(feature = "database-container-tests")]
#[path = "system_config_table/interleavings.rs"]
mod interleavings;

use std::fmt::Write as _;
use std::time::Duration;

use aster_forge_config::config_value_audit_string;
use aster_forge_config::{
    ConfigAudience, ConfigChangeEvent, ConfigChangeNotifier, ConfigCoreError, ConfigDefinition,
    ConfigNotification, ConfigNotificationError, ConfigNotificationSource, ConfigRegistry,
    ConfigReloadMessage, ConfigSensitivity, ConfigSource, ConfigValue, ConfigValueLookup,
    ConfigValueType, ConfigVisibility, DOMAIN, InMemoryConfigNotifier,
    SYSTEM_CONFIG_PAGE_MAX_LIMIT, SeedReport, Seeded, SyncRuntimeConfig, SystemConfigEntry,
    SystemConfigPageRequest, SystemConfigStore, SystemConfigStoreConfig, SystemConfigStoreError,
    SystemConfigUpsert, migrations, normalize_bounded_u64_config_value,
};
use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::transaction::{self, with_transaction};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use common::{Backend, NoProduct, TestDatabase, lock, migrate_config};
use futures::FutureExt;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::SchemaManager;
use std::future::Future;
use tokio::sync::{broadcast::error::RecvError, oneshot};

const TABLE: &str = "aster_forge_system_config";
/// How long a coordinated two-connection scenario may take before the test fails.
const COORDINATION_TIMEOUT: Duration = Duration::from_mins(1);

// --- Registries -------------------------------------------------------------------------------

fn normalize_ttl(
    _: &dyn ConfigValueLookup,
    key: &str,
    value: &str,
) -> aster_forge_config::Result<String> {
    normalize_bounded_u64_config_value(key, value, 1, 60)
}

fn require_enabled(
    lookup: &dyn ConfigValueLookup,
    _: &str,
    _: &str,
) -> aster_forge_config::Result<()> {
    if lookup.get_config_value("enabled").as_deref() != Some("true") {
        return Err(ConfigCoreError::invalid_value("requires enabled=true"));
    }
    Ok(())
}

/// A sensitive number with a normalizer and a dependency on the custom key `enabled`: the write
/// boundary's subject. Its rows are written by the tests, never seeded.
const TTL: ConfigDefinition = ConfigDefinition {
    key: "ttl",
    value_type: ConfigValueType::Number,
    is_sensitive: true,
    normalize_fn: Some(normalize_ttl),
    dependency_validator_fn: Some(require_enabled),
    ..ConfigDefinition::private_system()
};
static WRITE_REGISTRY: ConfigRegistry = ConfigRegistry::new(&[
    TTL,
    ConfigDefinition {
        key: "restart_ttl",
        requires_restart: true,
        ..TTL
    },
]);
const WRITE_CONFIG: SystemConfigStoreConfig = SystemConfigStoreConfig::new(&WRITE_REGISTRY, &[]);

fn site_name() -> String {
    "Aster".to_owned()
}

const SITE_NAME: ConfigDefinition = ConfigDefinition {
    key: "site_name",
    default_fn: site_name,
    category: "site",
    description: "The site name",
    visibility: ConfigVisibility::Public,
    ..ConfigDefinition::private_system()
};
/// Plain seeded definitions, and a deprecated key the seeding deletes.
static SEED_REGISTRY: ConfigRegistry = ConfigRegistry::new(&[
    SITE_NAME,
    ConfigDefinition {
        key: "site_secret",
        is_sensitive: true,
        visibility: ConfigVisibility::Private,
        description: "A secret",
        ..SITE_NAME
    },
]);
const SEED_CONFIG: SystemConfigStoreConfig =
    SystemConfigStoreConfig::new(&SEED_REGISTRY, &["retired_key"]);

// --- Helpers ----------------------------------------------------------------------------------

fn upsert<'a>(key: &'a str, value: &'a str) -> SystemConfigUpsert<'a> {
    SystemConfigUpsert {
        key,
        value,
        visibility: None,
        sensitivity: None,
        updated_by: None,
    }
}

/// The store over `database`, connected from the config set's startup.
async fn migrated(database: &TestDatabase, config: SystemConfigStoreConfig) -> SystemConfigStore {
    let ready = migrate_config(&database.db).await.expect("migrate");
    SystemConfigStore::connect_with(&ready, config).expect("store")
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn scalar(db: &impl ConnectionTrait, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("scalar query")
        .expect("scalar row")
        .try_get_by_index::<i64>(0)
        .expect("scalar value")
}

/// `sql` with `?` placeholders, numbered for `PostgreSQL`.
fn placeholders(backend: DatabaseBackend, sql: &str) -> String {
    if backend != DatabaseBackend::Postgres {
        return sql.to_owned();
    }
    let mut numbered = String::with_capacity(sql.len());
    let mut index = 0;
    for character in sql.chars() {
        if character == '?' {
            index += 1;
            write!(numbered, "${index}").expect("write to a string");
        } else {
            numbered.push(character);
        }
    }
    numbered
}

// --- Startup contract -------------------------------------------------------------------------

/// An empty database plus the config set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
async fn the_config_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = migrate_config(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE]
    );
    let store = SystemConfigStore::connect_with(&ready, SEED_CONFIG).expect("store");
    assert_eq!(
        store.ensure_defaults().await.expect("seed"),
        SeedReport {
            inserted: 2,
            deprecated_deleted: 0,
        }
    );
    let preflight = SchemaPreflight::new(&database.db)
        .require::<SystemConfigStore>()
        .run()
        .await
        .expect("preflight");
    let reader =
        SystemConfigStore::connect_with(&preflight, SEED_CONFIG).expect("store from the preflight");
    assert_eq!(
        reader.list_all().await.expect("list"),
        store.list_all().await.expect("list")
    );
    database.cleanup().await;
}

/// Without the config set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
async fn without_the_config_set_the_table_is_missing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = SystemConfigStore::connect_with(&ready, SEED_CONFIG).expect_err("not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("SystemConfigStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.config`'s migrations"),
        "{error}"
    );
    let error = SchemaPreflight::new(&database.db)
        .require::<SystemConfigStore>()
        .run()
        .await
        .expect_err("no table");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_config(&database.db).await.expect("migrate");
    database
        .db
        .execute_unprepared(&format!("ALTER TABLE {TABLE} DROP COLUMN namespace"))
        .await
        .expect("drop column");
    let error = migrate_config(&database.db).await.expect_err("column gone");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["namespace"],
        }]
    );
    database.cleanup().await;
}

/// Extending the config domain twice is an assembly error before any database access.
async fn extending_config_twice_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let error = run_product_migrations::<NoProduct>(
        &database.db,
        ForgeMigrations::new()
            .extend(migrations())
            .extend(migrations()),
        &lock(),
    )
    .await
    .expect_err("config twice");
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(domain))
                if domain == &DOMAIN
        ),
        "{error:?}"
    );
    assert!(
        !has_table(&database.db, FORGE_MIGRATION_TABLE).await,
        "nothing touched the database"
    );
    assert!(!has_table(&database.db, TABLE).await);
    database.cleanup().await;
}

/// History entries this build does not know stop startup before any change: the config entries
/// when the domain is no longer extended, and a config entry from a newer build.
async fn unknown_config_history_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_config(&database.db).await.expect("migrate");
    let error = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect_err("config dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.config/m20261204_000001_system_config"]
    );
    let future = "com.astercosm.forge.config/m20991231_000001_future";
    database
        .db
        .execute_raw(Statement::from_sql_and_values(
            database.backend(),
            placeholders(
                database.backend(),
                "INSERT INTO aster_forge_migrations (version, applied_at) VALUES (?, 0)",
            ),
            [future.into()],
        ))
        .await
        .expect("record a future entry");
    let error = migrate_config(&database.db)
        .await
        .expect_err("entry from a newer build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [future]);
    database.cleanup().await;
}

// --- Facade -----------------------------------------------------------------------------------

/// A custom row at the column limits round-trips unchanged: a 128-character key of multi-byte
/// characters, a 65 535-byte value (`MySQL`'s `TEXT` limit) with quotes, newlines and non-ASCII
/// text, sensitivity, the authenticated audience and the largest actor id. What the upsert
/// returns equals a fresh read through every read path.
async fn facade_round_trip(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    let key: String = "键🔑k".repeat(42) + "ab";
    assert_eq!(key.chars().count(), 128);
    let mut value = String::from("it's \"quoted\"\nline two\t键 🔑 ");
    value.push_str(&"v".repeat(65_535 - value.len()));
    assert_eq!(value.len(), 65_535);
    let written = store
        .upsert(SystemConfigUpsert {
            key: &key,
            value: &value,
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

    let reader = SystemConfigStore::connect_with(
        &SchemaPreflight::new(&database.second_connection().await)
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
    let locked = with_transaction(&database.db, async |txn| store.lock_key_in(txn, &key).await)
        .await
        .expect("lock");
    assert_eq!(locked, written, "the lock returns the stored row");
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
                ..upsert(key, "value")
            })
            .await
            .expect("custom row");
    }
}

/// Seeding (with the deprecated-key cleanup), the cursor pages and the audiences.
async fn seeding_pages_and_audiences(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store
        .upsert(upsert("retired_key", "old"))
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
    let mut after_id = None;
    let mut paged = Vec::new();
    for (index, (expected_len, expected_more)) in
        [(2, true), (2, true), (1, false)].into_iter().enumerate()
    {
        let page = store
            .list_page(SystemConfigPageRequest { limit: 2, after_id })
            .await
            .expect("page");
        assert_eq!(page.total, 5);
        assert_eq!(
            (page.items.len(), page.has_more),
            (expected_len, expected_more),
            "page {index}"
        );
        let next = page.items.last().map(|entry| entry.id);
        assert!(
            next.is_some() && next > after_id,
            "page {index}: the cursor moves forward ({after_id:?} -> {next:?})"
        );
        after_id = next;
        paged.extend(page.items);
    }
    assert_eq!(paged, all, "the pages cover every row once, by id");
    database.cleanup().await;
}

/// The page size is clamped to `1..=SYSTEM_CONFIG_PAGE_MAX_LIMIT` (100): with 102 rows, limits
/// 0, 1, 99, 100, 101 and `u64::MAX` return 1, 1, 99, 100, 100 and 100 rows, and the cursor after
/// a capped page continues with the rest.
async fn page_limits_at_the_cap(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    for index in 0..102 {
        store
            .upsert(upsert(&format!("custom.page.{index:03}"), "value"))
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
            .list_page(SystemConfigPageRequest {
                limit,
                after_id: None,
            })
            .await
            .expect("page");
        assert_eq!(page.items.len(), expected, "limit {limit}");
        assert_eq!(page.total, 102);
        assert!(page.has_more, "limit {limit}");
    }
    let first = store
        .list_page(SystemConfigPageRequest {
            limit: u64::MAX,
            after_id: None,
        })
        .await
        .expect("first page");
    let rest = store
        .list_page(SystemConfigPageRequest {
            limit: u64::MAX,
            after_id: first.items.last().map(|entry| entry.id),
        })
        .await
        .expect("rest");
    assert_eq!(rest.items.len(), 2);
    assert!(!rest.has_more);
    let mut all = first.items;
    all.extend(rest.items);
    assert_eq!(all, store.list_all().await.expect("list"));
    database.cleanup().await;
}

/// A rewrite keeps the last editor, deletes refuse system rows, and every transactional write
/// rolls back with the product's transaction.
async fn transactional_writes(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store.ensure_defaults().await.expect("seed");
    seed_custom_rows(&store).await;

    let before = store
        .find("custom.public")
        .await
        .expect("find")
        .expect("row");
    let rewritten = with_transaction(&database.db, async |txn| {
        store
            .rewrite_value_in(txn, "custom.public", |value| Some(value.to_uppercase()))
            .await
    })
    .await
    .expect("rewrite");
    assert!(rewritten);
    let after = store
        .find("custom.public")
        .await
        .expect("find")
        .expect("row");
    assert_eq!(after.value, "VALUE");
    assert_eq!(
        (after.updated_at, after.updated_by),
        (before.updated_at, before.updated_by),
        "a rewrite keeps the last editor"
    );

    // Every transactional write rolls back with the product's transaction.
    let snapshot = store.list_all().await.expect("list");
    let txn = transaction::begin(&database.db).await.expect("begin");
    store
        .upsert_in(&txn, upsert("custom.new", "inserted"))
        .await
        .expect("insert");
    store
        .upsert_in(&txn, upsert("site_name", "updated"))
        .await
        .expect("update");
    store
        .delete_custom_in(&txn, "custom.private")
        .await
        .expect("delete");
    assert!(
        store
            .rewrite_value_in(&txn, "custom.signed_in", |_| Some("rewritten".to_owned()))
            .await
            .expect("rewrite")
    );
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(store.list_all().await.expect("list"), snapshot);

    with_transaction(&database.db, async |txn| {
        store.delete_custom_in(txn, "custom.private").await
    })
    .await
    .expect("delete");
    let error = with_transaction(&database.db, async |txn| {
        store.delete_custom_in(txn, "site_name").await
    })
    .await
    .expect_err("system rows stay");
    assert!(
        matches!(&error, SystemConfigStoreError::SystemKeyDeletionForbidden { key } if key == "site_name"),
        "{error:?}"
    );
    assert_eq!(store.find("custom.private").await.expect("find"), None);
    database.cleanup().await;
}

/// Keys compare byte for byte on every backend (`utf8mb4_0900_bin` on `MySQL`): keys that differ
/// only in case or accent are distinct rows, each written, seeded, locked, rewritten and deleted
/// on its own.
async fn keys_compare_byte_for_byte(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    let upper = store
        .upsert(SystemConfigUpsert {
            visibility: Some(ConfigVisibility::Public),
            updated_by: Some(42),
            ..upsert("SITE_NAME", "operator value")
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
        rows.push(store.upsert(upsert(key, key)).await.expect("distinct row"));
    }
    for row in &rows {
        assert_eq!(row.value, row.key, "each key wrote its own row");
        assert_eq!(
            store.find(&row.key).await.expect("find").as_ref(),
            Some(row)
        );
    }
    with_transaction(&database.db, async |txn| {
        assert_eq!(store.lock_key_in(txn, "foo").await?.value, "foo");
        assert!(
            store
                .rewrite_value_in(txn, "Foo", |_| Some("rewritten".to_owned()))
                .await?
        );
        store.delete_custom_in(txn, "FOO").await
    })
    .await
    .expect("one key at a time");
    let values = |key: &'static str| {
        let store = store.clone();
        async move { store.find(key).await.expect("find").map(|row| row.value) }
    };
    assert_eq!(values("Foo").await.as_deref(), Some("rewritten"));
    assert_eq!(values("foo").await.as_deref(), Some("foo"));
    assert_eq!(values("FOO").await, None);
    assert_eq!(values("föo").await.as_deref(), Some("föo"));
    assert_eq!(values("foo ").await.as_deref(), Some("foo "));
    assert_eq!(store.find("SITE_NAME").await.expect("find"), Some(upper));
    database.cleanup().await;
}

// --- Locks (#172 D3) --------------------------------------------------------------------------

const LOCKED_KEY: &str = "custom.limit";

/// The server session id of `connection`, a pool of one connection (see
/// `TestDatabase::second_connection`): `pg_backend_pid()` on `PostgreSQL`, `CONNECTION_ID()` on
/// `MySQL`. `SQLite` has no sessions to observe: a writer waits in its busy handler.
async fn session_id(backend: Backend, connection: &DatabaseConnection) -> Option<i64> {
    let sql = match backend {
        Backend::Sqlite => None,
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => Some("SELECT pg_backend_pid()::bigint"),
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => Some("SELECT CAST(CONNECTION_ID() AS SIGNED)"),
    }?;
    Some(scalar(connection, sql).await)
}

/// Whether the session `session` waits for a lock right now, keyed by the contender's own
/// session.
///
/// On `MySQL` this reads `performance_schema.data_lock_waits`, which the lock system fills
/// live. It must not read `information_schema.innodb_trx`, nor `sys.innodb_lock_waits`, which
/// joins it: `InnoDB` serves that table from a cache it refreshes only when the cache's last
/// read is more than 100 ms old, so [`expect_blocked`]'s 20 ms polls keep serving the snapshot
/// of the first poll. A contender that starts waiting after that poll is never seen; in CI
/// (Full Validation on 35d4e22e) the cache still showed the previous interleaving's
/// transactions 30 s later, while `SHOW ENGINE INNODB STATUS` showed this session waiting
/// (#270).
async fn session_waits(db: &DatabaseConnection, backend: Backend, session: i64) -> bool {
    let sql: Option<&str> = match backend {
        Backend::Sqlite => None,
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => Some(
            "SELECT COUNT(*)::bigint FROM pg_stat_activity \
             WHERE pid = $1 AND wait_event_type = 'Lock'",
        ),
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => Some(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM performance_schema.data_lock_waits w \
             JOIN performance_schema.threads t ON t.THREAD_ID = w.REQUESTING_THREAD_ID \
             WHERE t.PROCESSLIST_ID = ?",
        ),
    };
    let Some(sql) = sql else {
        return false;
    };
    db.query_one_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        sql,
        [session.into()],
    ))
    .await
    .expect("lock wait query")
    .expect("lock wait row")
    .try_get_by_index::<i64>(0)
    .expect("lock wait count")
        > 0
}

/// What the server shows about locks and sessions right now, for a failure message: the
/// observer's own database and session, every lock wait with its holder and every session
/// (unfiltered, read live from `performance_schema` and the processlist, see [`session_waits`])
/// and the transactions section of `SHOW ENGINE INNODB STATUS` on `MySQL`; every session of the
/// database and the sessions blocking it on `PostgreSQL`. Every column is read as text. A failure
/// in CI then carries its own evidence.
async fn lock_evidence(db: &DatabaseConnection, backend: Backend, session: i64) -> String {
    let queries: &[&str] = match backend {
        Backend::Sqlite => &[],
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => &[
            "SELECT concat_ws(' | ', current_database(), pg_backend_pid())",
            "SELECT concat_ws(' | ', pid, state, wait_event_type, wait_event, \
             pg_blocking_pids(pid)::text, left(query, 200)) \
             FROM pg_stat_activity WHERE datname = current_database()",
        ],
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => &[
            "SELECT CONCAT_WS(' | ', DATABASE(), CONNECTION_ID())",
            "SELECT CONCAT_WS(' | ', waiter.PROCESSLIST_ID, 'waits for', holder.PROCESSLIST_ID, \
             l.OBJECT_SCHEMA, l.OBJECT_NAME, IFNULL(l.INDEX_NAME, '-'), l.LOCK_MODE, \
             IFNULL(l.LOCK_DATA, '-')) \
             FROM performance_schema.data_lock_waits w \
             JOIN performance_schema.threads waiter ON waiter.THREAD_ID = w.REQUESTING_THREAD_ID \
             JOIN performance_schema.threads holder ON holder.THREAD_ID = w.BLOCKING_THREAD_ID \
             JOIN performance_schema.data_locks l \
             ON l.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID",
            "SELECT CONCAT_WS(' | ', id, user, IFNULL(db, '-'), command, time, \
             IFNULL(state, '-'), IFNULL(LEFT(info, 200), '-')) FROM information_schema.processlist",
        ],
    };
    if queries.is_empty() {
        return String::new();
    }
    let mut evidence = format!("contender session {session}");
    for sql in queries {
        let _ = write!(evidence, "\n-- {sql}");
        match db
            .query_all_raw(Statement::from_string(db.get_database_backend(), *sql))
            .await
        {
            Ok(rows) => {
                for row in rows {
                    let text = row
                        .try_get_by_index::<Option<String>>(0)
                        .map_or_else(|error| format!("<{error}>"), Option::unwrap_or_default);
                    let _ = write!(evidence, "\n  {text}");
                }
            }
            Err(error) => {
                let _ = write!(evidence, "\n  error: {error}");
            }
        }
    }
    #[cfg(feature = "database-container-tests")]
    if matches!(backend, Backend::MySql) {
        let status = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                "SHOW ENGINE INNODB STATUS",
            ))
            .await
            .map(|row| row.and_then(|row| row.try_get::<String>("", "Status").ok()));
        let transactions = match status {
            Ok(Some(status)) => status.split_once("TRANSACTIONS\n------------").map_or(
                status.clone(),
                |(_, rest)| {
                    rest.split_once("--------\nFILE I/O")
                        .map_or(rest, |(section, _)| section)
                        .to_owned()
                },
            ),
            Ok(None) => "<no status>".to_owned(),
            Err(error) => format!("error: {error}"),
        };
        let _ = write!(
            evidence,
            "\n-- SHOW ENGINE INNODB STATUS (TRANSACTIONS){transactions}"
        );
    }
    evidence
}

/// How a concurrent writer stood while a lock holder was paused.
#[derive(Debug)]
enum Contender<T> {
    /// The server showed it waiting for a lock.
    Blocked,
    /// It finished first (the holder held no lock it needed).
    Finished(T),
    /// It neither waited visibly nor finished within [`VISIBLE_WAIT_TIMEOUT`].
    TimedOut,
}

/// The session setting that ends lock waits quickly.
fn short_lock_waits(backend: Backend) -> &'static str {
    match backend {
        Backend::Sqlite => "PRAGMA busy_timeout = 50",
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => "SET lock_timeout = '50ms'",
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => "SET SESSION innodb_lock_wait_timeout = 1",
    }
}

/// How long a contender may stay invisible before [`expect_blocked`] records a snapshot of the
/// server's locks while it is still pending.
const SNAPSHOT_AFTER: Duration = Duration::from_secs(5);

/// How long [`expect_blocked`] waits to see the contender's lock wait: shorter than `MySQL`'s
/// 50-second `innodb_lock_wait_timeout`, so the evidence is taken while the contender still
/// waits, and than [`COORDINATION_TIMEOUT`], which callers wrap around the whole interleaving.
const VISIBLE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Polls `contender` until it finishes or the server shows the session `session` waiting for a
/// lock, and panics with the server's lock evidence (see [`lock_evidence`]) unless it waits:
/// one snapshot taken [`SNAPSHOT_AFTER`] into a still-pending, still-invisible wait, and one at
/// the failure. `what` names the expectation. Bounded by [`VISIBLE_WAIT_TIMEOUT`].
async fn expect_blocked<F>(
    db: &DatabaseConnection,
    backend: Backend,
    session: i64,
    contender: &mut F,
    what: &str,
) where
    F: Future + Unpin,
    F::Output: std::fmt::Debug,
{
    let started = tokio::time::Instant::now();
    let mut pending_snapshot = None;
    let state = tokio::time::timeout(VISIBLE_WAIT_TIMEOUT, async {
        loop {
            let blocked = async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                session_waits(db, backend, session).await
            };
            tokio::select! {
                result = &mut *contender => return Contender::Finished(result),
                blocked = blocked => if blocked { return Contender::Blocked; }
            }
            if pending_snapshot.is_none() && started.elapsed() >= SNAPSHOT_AFTER {
                pending_snapshot = Some(lock_evidence(db, backend, session).await);
            }
        }
    })
    .await
    .unwrap_or(Contender::TimedOut);
    if !matches!(state, Contender::Blocked) {
        let at_failure = lock_evidence(db, backend, session).await;
        let pending = pending_snapshot.unwrap_or_else(|| "<none>".to_owned());
        panic!(
            "{what}: {state:?}\n== while pending, {SNAPSHOT_AFTER:?} in ==\n{pending}\n== at the failure ==\n{at_failure}"
        );
    }
}

/// Asserts that a connection with short lock waits cannot lock [`LOCKED_KEY`] now: the attempt
/// fails with a retryable lock timeout. Returns whether the attempt's transaction began: on
/// `SQLite` it does not (the wait is at `BEGIN IMMEDIATE`), on `PostgreSQL` and `MySQL` it does
/// (the wait is at the row lock).
async fn assert_locked_out(probe: &DatabaseConnection, store: &SystemConfigStore) -> bool {
    let began = std::sync::atomic::AtomicBool::new(false);
    let error = with_transaction(probe, async |txn| {
        began.store(true, std::sync::atomic::Ordering::SeqCst);
        store.lock_key_in(txn, LOCKED_KEY).await
    })
    .await
    .expect_err("the key is locked");
    let SystemConfigStoreError::Database(database_error) = &error else {
        panic!("expected a database error, got {error:?}");
    };
    assert_eq!(
        database_error.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout),
        "{database_error:?}"
    );
    assert!(database_error.is_retryable());
    began.load(std::sync::atomic::Ordering::SeqCst)
}

/// Locks `LOCKED_KEY` in a transaction on `db`, in a task of its own (another process, in
/// effect): once locked it signals `locked`, waits for `release`, writes `write` if given, and
/// commits. Returns the row it locked.
fn spawn_holder(
    db: DatabaseConnection,
    store: SystemConfigStore,
    write: Option<&'static str>,
    locked: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<Result<SystemConfigEntry, SystemConfigStoreError>> {
    tokio::spawn(async move {
        with_transaction(&db, async |txn| {
            let seen = store.lock_key_in(txn, LOCKED_KEY).await?;
            locked.send(()).expect("the test waits for the lock");
            release.await.expect("the test releases the holder");
            if let Some(value) = write {
                store.upsert_in(txn, upsert(LOCKED_KEY, value)).await?;
            }
            Ok(seen)
        })
        .await
    })
}

/// A holder locks the key and, before it commits, writes the value its decision produced. A
/// contender on another connection that locks the same key gets the committed value once the
/// holder commits, never the one the holder replaced, and a contender with short lock waits
/// fails with a retryable lock timeout while the holder is open.
///
/// Where the contender waits differs. `PostgreSQL` and `MySQL` wait at the row lock
/// (`FOR UPDATE`): the contender's transaction begins, and the server shows it waiting until the
/// holder commits. `SQLite` has no row locks and serializes writers at `BEGIN IMMEDIATE`: the
/// short-timeout contender gives up before its transaction begins, which is the deterministic
/// signal; the waiting contender's busy wait is not observable, so there the test only checks
/// what it reads after the commit.
async fn a_second_holder_waits_and_reads_the_committed_value(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store
        .upsert(upsert(LOCKED_KEY, "before"))
        .await
        .expect("row");
    let second = database.second_connection().await;
    let impatient = database.second_connection().await;
    impatient
        .execute_unprepared(short_lock_waits(backend))
        .await
        .expect("short lock waits");
    let (locked_tx, locked) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let holder = spawn_holder(
        database.db.clone(),
        store.clone(),
        Some("decided by the holder"),
        locked_tx,
        release_rx,
    );
    let contender = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        locked.await.expect("the holder locked");
        let began = assert_locked_out(&impatient, &store).await;
        let session = session_id(backend, &second).await;
        assert_eq!(
            began,
            session.is_some(),
            "SQLite waits at BEGIN, the other backends at the row lock"
        );
        let attempt = with_transaction(&second, async |txn| {
            store.lock_key_in(txn, LOCKED_KEY).await
        });
        tokio::pin!(attempt);
        if let Some(session) = session {
            expect_blocked(
                &database.db,
                backend,
                session,
                &mut attempt,
                "the contender locked while the holder held the lock",
            )
            .await;
        }
        release.send(()).expect("the holder waits");
        attempt.await
    })
    .await
    .expect("the contender should finish");
    let holder = tokio::time::timeout(COORDINATION_TIMEOUT, holder)
        .await
        .expect("the holder should finish")
        .expect("holder task");
    assert_eq!(holder.expect("the holder commits").value, "before");
    assert_eq!(
        contender
            .expect("the contender locks after the commit")
            .value,
        "decided by the holder"
    );
    second.close().await.expect("close");
    impatient.close().await.expect("close");
    database.cleanup().await;
}

// --- Write boundary ---------------------------------------------------------------------------

/// The product's audit table, with a `CHECK` the audit-failure case violates and, where the
/// backend has deferred constraints, a foreign key checked only at commit.
async fn create_product_audit(db: &DatabaseConnection) {
    let deferred = match db.get_database_backend() {
        DatabaseBackend::MySql => "",
        _ => " DEFERRABLE INITIALLY DEFERRED",
    };
    let action = match db.get_database_backend() {
        DatabaseBackend::MySql => "VARCHAR(32)",
        _ => "TEXT",
    };
    db.execute_unprepared("CREATE TABLE audit_actors (id BIGINT PRIMARY KEY)")
        .await
        .expect("audit actors");
    db.execute_unprepared(&format!(
        "CREATE TABLE product_audit (
            config_key TEXT NOT NULL,
            action {action} NOT NULL CHECK (action = 'config.write'),
            value TEXT NOT NULL,
            actor BIGINT,
            FOREIGN KEY (actor) REFERENCES audit_actors (id){deferred}
        )"
    ))
    .await
    .expect("product audit");
}

/// Removes what a previous write-boundary scenario left: its rows, the product's audit tables
/// and the update trigger.
async fn reset_write_boundary(db: &DatabaseConnection) {
    let statements: &[&str] = match db.get_database_backend() {
        DatabaseBackend::Postgres => &[
            "DROP TRIGGER IF EXISTS reject_write ON aster_forge_system_config",
            "DROP FUNCTION IF EXISTS reject_write()",
        ],
        _ => &["DROP TRIGGER IF EXISTS reject_write"],
    };
    for statement in statements.iter().chain(&[
        "DROP TABLE IF EXISTS product_audit",
        "DROP TABLE IF EXISTS audit_actors",
        "DELETE FROM aster_forge_system_config",
    ]) {
        db.execute_unprepared(statement).await.expect("reset");
    }
}

/// Makes every update of the config table fail.
async fn reject_updates(db: &DatabaseConnection) {
    let statements: &[&str] = match db.get_database_backend() {
        // Only value updates fail: SQLite's lock (`UPDATE … SET key = key`) still succeeds, so the
        // failure is the store's value write.
        DatabaseBackend::Sqlite => &[
            "CREATE TRIGGER reject_write BEFORE UPDATE OF value ON aster_forge_system_config \
             BEGIN SELECT RAISE(ABORT, 'write rejected'); END",
        ],
        DatabaseBackend::Postgres => &[
            "CREATE FUNCTION reject_write() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'write rejected'; END $$ LANGUAGE plpgsql",
            "CREATE TRIGGER reject_write BEFORE UPDATE OF value ON aster_forge_system_config \
             FOR EACH ROW EXECUTE FUNCTION reject_write()",
        ],
        _ => &[
            "CREATE TRIGGER reject_write BEFORE UPDATE ON aster_forge_system_config \
             FOR EACH ROW BEGIN IF NOT (NEW.value <=> OLD.value) THEN \
             SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'write rejected'; END IF; END",
        ],
    };
    for statement in statements {
        db.execute_unprepared(statement)
            .await
            .expect("reject updates");
    }
}

#[derive(Debug, thiserror::Error)]
enum WriteError {
    #[error("the value is invalid")]
    Core(#[from] ConfigCoreError),
    #[error("the config store failed")]
    Store(#[from] SystemConfigStoreError),
    #[error("the transaction failed")]
    Database(#[from] DbError),
    #[error("encoding failed")]
    Encoding,
    #[error("audit failed")]
    Audit,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    None,
    Encoding,
    Audit,
    Commit,
}

/// The write-boundary state on a migrated database: a fresh table with seeded rows, the product's
/// audit table and a runtime snapshot of the rows.
struct WriteFixture<'a> {
    db: &'a DatabaseConnection,
    store: &'a SystemConfigStore,
    runtime: SyncRuntimeConfig<SystemConfigEntry>,
}

impl<'a> WriteFixture<'a> {
    async fn new(db: &'a DatabaseConnection, store: &'a SystemConfigStore) -> Self {
        reset_write_boundary(db).await;
        create_product_audit(db).await;
        for (key, value) in [("ttl", "5"), ("restart_ttl", "5"), ("enabled", "true")] {
            store.upsert(upsert(key, value)).await.expect("seed");
        }
        let runtime = SyncRuntimeConfig::new();
        runtime.replace(store.list_all().await.expect("list"));
        Self { db, store, runtime }
    }

    fn db(&self) -> &DatabaseConnection {
        self.db
    }

    async fn audit_values(&self) -> Vec<String> {
        let mut values = self
            .db()
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT value FROM product_audit",
            ))
            .await
            .expect("audit rows")
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).expect("value"))
            .collect::<Vec<_>>();
        // The table has no order of its own.
        values.sort();
        values
    }

    /// A test-only product service: Forge never owns encoding or audit policy. Validate, encode,
    /// write and audit in one transaction, then update the snapshot and publish the reload.
    async fn save(
        &self,
        notifier: &dyn ConfigChangeNotifier,
        key: &str,
        value: &ConfigValue,
        failure: Failure,
    ) -> Result<SystemConfigEntry, WriteError> {
        let before = self.runtime.snapshot();
        let normalized = WRITE_REGISTRY.value_to_storage_for_key(&before, key, value)?;
        if failure == Failure::Encoding {
            return Err(WriteError::Encoding);
        }
        // Opaque fixture, not an encryption implementation.
        let encoded = format!("secret:v1:fixture:{normalized}");
        let backend = self.db.get_database_backend();
        let saved = with_transaction(self.db(), async |txn| -> Result<_, WriteError> {
            let saved = self
                .store
                .upsert_in(
                    txn,
                    SystemConfigUpsert {
                        updated_by: Some(42),
                        ..upsert(key, &encoded)
                    },
                )
                .await?;
            assert_eq!(
                self.runtime.snapshot(),
                before,
                "uncommitted writes must not reach the runtime"
            );
            // Redacted by the saved row, which knows a sensitivity the registry may not.
            let audit_value = config_value_audit_string(
                saved.value_type,
                normalized.clone(),
                saved.is_sensitive,
                |_| {},
            );
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                placeholders(
                    backend,
                    "INSERT INTO product_audit (config_key, action, value, actor) \
                     VALUES (?, ?, ?, ?)",
                ),
                [
                    key.into(),
                    (if failure == Failure::Audit {
                        "invalid"
                    } else {
                        "config.write"
                    })
                    .into(),
                    audit_value.into(),
                    (if failure == Failure::Commit {
                        Some(999_i64)
                    } else {
                        None
                    })
                    .into(),
                ],
            ))
            .await
            .map_err(|_| WriteError::Audit)?;
            Ok(saved)
        })
        .await?;
        self.runtime.apply(saved.clone());
        notifier
            .publish_reload(ConfigReloadMessage::new(
                "test-product",
                "writer",
                [key],
                ConfigNotificationSource::Api,
            ))
            .await?;
        Ok(saved)
    }

    async fn assert_unchanged(
        &self,
        rows: &[SystemConfigEntry],
        snapshot: &aster_forge_config::SyncConfigSnapshot,
        subscription: &mut ConfigNotification,
    ) {
        assert_eq!(self.store.list_all().await.expect("list"), rows);
        assert_eq!(&self.runtime.snapshot(), snapshot);
        assert_eq!(self.audit_values().await, Vec::<String>::new());
        assert!(subscription.recv().now_or_never().is_none());
    }
}

/// The store writes storage strings verbatim: values the registry would reject, an opaque
/// envelope and an empty string, on a sensitive system key. The registry supplies the row's
/// metadata (custom visibility is ignored), and the actor is recorded.
async fn writes_are_verbatim(db: &DatabaseConnection, store: &SystemConfigStore) {
    let fixture = WriteFixture::new(db, store).await;
    let id = fixture
        .store
        .find("ttl")
        .await
        .expect("find")
        .expect("row")
        .id;
    for value in ["not-a-number", "61", "secret:v1:opaque-envelope", ""] {
        assert!(
            WRITE_REGISTRY
                .normalize_value(&|_: &str| None, "ttl", value)
                .is_err()
        );
        let row = fixture
            .store
            .upsert(SystemConfigUpsert {
                visibility: Some(ConfigVisibility::Public),
                updated_by: Some(42),
                ..upsert("ttl", value)
            })
            .await
            .expect("verbatim write");
        assert_eq!(row.id, id);
        assert_eq!(row.value, value);
        assert_eq!(row.value_type, ConfigValueType::Number);
        assert!(row.is_sensitive);
        assert_eq!(row.source, ConfigSource::System);
        assert_eq!(row.visibility, ConfigVisibility::Private);
        assert_eq!(row.updated_by, Some(42));
        assert_eq!(fixture.store.find("ttl").await.expect("find"), Some(row));
    }
}

/// Values the registry rejects, and a value whose dependency fails, stop before the transaction.
async fn validation_failures_change_nothing(db: &DatabaseConnection, store: &SystemConfigStore) {
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    let mut subscription = notifier.subscribe().await.expect("subscribe");
    let rows = fixture.store.list_all().await.expect("list");
    let snapshot = fixture.runtime.snapshot();
    for value in [
        ConfigValue::from("invalid"),
        ConfigValue::from("NaN"),
        ConfigValue::from("0"),
        ConfigValue::from("61"),
        ConfigValue::StringArray(vec![]),
    ] {
        assert!(matches!(
            fixture.save(&notifier, "ttl", &value, Failure::None).await,
            Err(WriteError::Core(_))
        ));
        fixture
            .assert_unchanged(&rows, &snapshot, &mut subscription)
            .await;
    }
    let mut disabled = fixture.runtime.get_model("enabled").expect("enabled");
    "false".clone_into(&mut disabled.value);
    fixture.runtime.apply(disabled);
    let snapshot = fixture.runtime.snapshot();
    assert!(matches!(
        fixture
            .save(&notifier, "ttl", &ConfigValue::from("5"), Failure::None)
            .await,
        Err(WriteError::Core(ConfigCoreError::InvalidValue(_)))
    ));
    fixture
        .assert_unchanged(&rows, &snapshot, &mut subscription)
        .await;
}

/// An encoding failure, an audit failure, a failure at commit (where the backend defers a
/// constraint to commit; `MySQL` has no deferred constraints) and a rejected update leave the
/// table, the snapshot, the audit and the notifications unchanged, one after another on the same
/// state.
async fn failures_stay_inside_the_transaction(db: &DatabaseConnection, store: &SystemConfigStore) {
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    let mut subscription = notifier.subscribe().await.expect("subscribe");
    let rows = fixture.store.list_all().await.expect("list");
    let snapshot = fixture.runtime.snapshot();
    let mut failures = vec![Failure::Encoding, Failure::Audit];
    if db.get_database_backend() != DatabaseBackend::MySql {
        failures.push(Failure::Commit);
    }
    for failure in failures {
        let error = fixture
            .save(&notifier, "ttl", &ConfigValue::from("60"), failure)
            .await
            .expect_err("the save fails");
        match failure {
            Failure::Encoding => assert!(matches!(error, WriteError::Encoding), "{error:?}"),
            Failure::Audit => assert!(matches!(error, WriteError::Audit), "{error:?}"),
            Failure::Commit => assert!(matches!(error, WriteError::Database(_)), "{error:?}"),
            Failure::None => unreachable!(),
        }
        fixture
            .assert_unchanged(&rows, &snapshot, &mut subscription)
            .await;
    }

    reject_updates(fixture.db()).await;
    let error = fixture
        .save(&notifier, "ttl", &ConfigValue::from("60"), Failure::None)
        .await
        .expect_err("the update is rejected");
    assert!(
        matches!(
            error,
            WriteError::Store(SystemConfigStoreError::Database(_))
        ),
        "{error:?}"
    );
    fixture
        .assert_unchanged(&rows, &snapshot, &mut subscription)
        .await;
}

/// The audit redacts by the saved row's sensitivity: an overwrite of a sensitive custom row with
/// `sensitivity: None` (the row stays sensitive), and a write to a sensitive custom row that a
/// registry key declaring it not sensitive took over, are both redacted; a plain custom row is
/// audited as written.
async fn audit_redaction_follows_the_saved_row(db: &DatabaseConnection, store: &SystemConfigStore) {
    fn label_default() -> String {
        "default label".to_owned()
    }
    static TAKEOVER: ConfigRegistry = ConfigRegistry::new(&[ConfigDefinition {
        key: "custom.label",
        default_fn: label_default,
        ..ConfigDefinition::private_system()
    }]);
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert("custom.token", "old token")
        })
        .await
        .expect("a sensitive custom row");
    store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert("custom.label", "old label")
        })
        .await
        .expect("a sensitive custom row a registry will take over");
    let seeding = SystemConfigStore::connect_with(
        &SchemaPreflight::new(db)
            .require::<SystemConfigStore>()
            .run()
            .await
            .expect("preflight"),
        SystemConfigStoreConfig::new(&TAKEOVER, &[]),
    )
    .expect("store");
    seeding.ensure_defaults().await.expect("take over");
    let taken = store
        .find("custom.label")
        .await
        .expect("find")
        .expect("row");
    assert_eq!(
        (taken.source, taken.is_sensitive),
        (ConfigSource::System, true)
    );

    for (key, value) in [
        ("custom.token", "new token"),
        ("custom.label", "new label"),
        ("custom.plain", "plain value"),
    ] {
        let saved = fixture
            .save(&notifier, key, &ConfigValue::from(value), Failure::None)
            .await
            .expect("save");
        assert_eq!(saved.is_sensitive, key != "custom.plain", "{key}");
    }
    assert_eq!(
        fixture.audit_values().await,
        [ConfigValue::REDACTED, ConfigValue::REDACTED, "plain value"],
        "sorted"
    );
}

/// A notifier that checks, when the reload is published, that the commit and the snapshot
/// update already happened.
struct ObservingNotifier<'a> {
    fixture: &'a WriteFixture<'a>,
    inner: &'a InMemoryConfigNotifier,
}

#[async_trait::async_trait]
impl ConfigChangeNotifier for ObservingNotifier<'_> {
    async fn publish_reload(&self, message: ConfigReloadMessage) -> aster_forge_config::Result<()> {
        for key in &message.keys {
            let committed = self.fixture.store.find(key).await.expect("find");
            assert_eq!(
                self.fixture.runtime.get_model(key),
                committed,
                "publish must follow the commit and the snapshot update"
            );
        }
        assert_eq!(self.fixture.audit_values().await, [ConfigValue::REDACTED]);
        self.inner.publish_reload(message).await
    }

    async fn subscribe(&self) -> aster_forge_config::Result<ConfigNotification> {
        self.inner.subscribe().await
    }
}

struct FailingNotifier;

#[async_trait::async_trait]
impl ConfigChangeNotifier for FailingNotifier {
    async fn publish_reload(&self, _: ConfigReloadMessage) -> aster_forge_config::Result<()> {
        Err(ConfigNotificationError::Channel(RecvError::Closed).into())
    }

    async fn subscribe(&self) -> aster_forge_config::Result<ConfigNotification> {
        Err(ConfigNotificationError::Channel(RecvError::Closed).into())
    }
}

/// A successful save commits, updates the snapshot, then publishes the keys only, with the audit
/// redacted; a restart-only key commits and notifies without changing the running value; a
/// notification failure cannot undo a committed write.
async fn committed_writes_update_the_snapshot_then_publish(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    let mut subscription = notifier.subscribe().await.expect("subscribe");
    let observing = ObservingNotifier {
        fixture: &fixture,
        inner: &notifier,
    };
    let saved = fixture
        .save(
            &observing,
            "ttl",
            &ConfigValue::from(" 060 "),
            Failure::None,
        )
        .await
        .expect("save");
    assert_eq!(saved.value, "secret:v1:fixture:60");
    assert_eq!(
        fixture.store.find("ttl").await.expect("find").as_ref(),
        Some(&saved)
    );
    assert_eq!(fixture.runtime.get_model("ttl"), Some(saved));
    assert_eq!(fixture.audit_values().await, [ConfigValue::REDACTED]);
    assert_eq!(
        subscription
            .recv()
            .now_or_never()
            .expect("published")
            .expect("event"),
        ConfigChangeEvent::Reload(ConfigReloadMessage::new(
            "test-product",
            "writer",
            ["ttl"],
            ConfigNotificationSource::Api
        ))
    );
    assert!(subscription.recv().now_or_never().is_none());

    let saved = fixture
        .save(
            &notifier,
            "restart_ttl",
            &ConfigValue::from("60"),
            Failure::None,
        )
        .await
        .expect("restart-only save");
    assert_eq!(
        fixture.store.find("restart_ttl").await.expect("find"),
        Some(saved)
    );
    assert_eq!(fixture.runtime.get("restart_ttl").as_deref(), Some("5"));
    assert_eq!(
        subscription
            .recv()
            .now_or_never()
            .expect("published")
            .expect("event"),
        ConfigChangeEvent::Reload(ConfigReloadMessage::new(
            "test-product",
            "writer",
            ["restart_ttl"],
            ConfigNotificationSource::Api
        )),
        "the reload names the restart-only key"
    );

    assert!(matches!(
        fixture
            .save(
                &FailingNotifier,
                "ttl",
                &ConfigValue::from("30"),
                Failure::None
            )
            .await,
        Err(WriteError::Core(ConfigCoreError::Notification(_)))
    ));
    assert_eq!(
        fixture
            .store
            .find("ttl")
            .await
            .expect("find")
            .expect("row")
            .value,
        "secret:v1:fixture:30"
    );
    assert_eq!(
        fixture.runtime.get("ttl").as_deref(),
        Some("secret:v1:fixture:30")
    );
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_config_set_makes_the_store_ready(backend).await;
    without_the_config_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_config_twice_is_refused(backend).await;
    unknown_config_history_is_refused(backend).await;
    facade_round_trip(backend).await;
    seeding_pages_and_audiences(backend).await;
    page_limits_at_the_cap(backend).await;
    transactional_writes(backend).await;
    keys_compare_byte_for_byte(backend).await;
    a_second_holder_waits_and_reads_the_committed_value(backend).await;
}

/// The write-boundary scenarios, on one migrated database.
async fn write_boundary(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, WRITE_CONFIG).await;
    writes_are_verbatim(&database.db, &store).await;
    validation_failures_change_nothing(&database.db, &store).await;
    failures_stay_inside_the_transaction(&database.db, &store).await;
    audit_redaction_follows_the_saved_row(&database.db, &store).await;
    committed_writes_update_the_snapshot_then_publish(&database.db, &store).await;
    database.cleanup().await;
}

async fn legacy_adoption(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    adoption::adoption(&database).await;
    database.cleanup().await;
}

async fn every_scenario(backend: Backend) {
    contract(backend).await;
    write_boundary(backend).await;
    legacy_adoption(backend).await;
}

#[tokio::test]
async fn sqlite_system_config_table() {
    every_scenario(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_system_config_table() {
    every_scenario(Backend::Postgres).await;
    interleavings::interleavings(Backend::Postgres).await;
    inserted_rows::inserted_rows(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_system_config_table() {
    every_scenario(Backend::MySql).await;
    interleavings::interleavings(Backend::MySql).await;
    inserted_rows::inserted_rows(Backend::MySql).await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<SystemConfigStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The release schema snapshot of the system config table
/// (`schema/<backend>/aster_forge_system_config.sql`, #169): it matches what the set creates,
/// and released entries never change. Regenerate with `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let current = TestDatabase::new(backend).await;
    let released = TestDatabase::new(backend).await;
    aster_forge_db_migration::test_support::assert_schema_snapshot(
        &current.db,
        &released.db,
        [migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current.cleanup().await;
    released.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_snapshot() {
    schema_snapshot(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_snapshot() {
    schema_snapshot(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_snapshot() {
    schema_snapshot(Backend::MySql).await;
}
