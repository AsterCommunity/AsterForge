//! The system config table through its public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). Tables are created only by this
//! crate's migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the config set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, seeding, pages, audiences, rewrites, deletes
//!   and rollbacks; key spellings (a conflict under `MySQL`'s case-insensitive default
//!   collation, distinct rows elsewhere).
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

use std::fmt::Write as _;
use std::time::Duration;

use aster_forge_config::{
    ConfigAudience, ConfigChangeEvent, ConfigChangeNotifier, ConfigCoreError, ConfigDefinition,
    ConfigNotification, ConfigNotificationSource, ConfigRegistry, ConfigReloadMessage,
    ConfigSensitivity, ConfigSource, ConfigValue, ConfigValueLookup, ConfigValueType,
    ConfigVisibility, DOMAIN, InMemoryConfigNotifier, SeedReport, Seeded, SyncRuntimeConfig,
    SystemConfigEntry, SystemConfigPageRequest, SystemConfigStore, SystemConfigStoreConfig,
    SystemConfigStoreError, SystemConfigUpsert, migrations, normalize_bounded_u64_config_value,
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
use tokio::sync::oneshot;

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
    let mut after_id = None;
    let mut paged = Vec::new();
    loop {
        let page = store
            .list_page(SystemConfigPageRequest { limit: 2, after_id })
            .await
            .expect("page");
        assert_eq!(page.total, 5);
        after_id = page.items.last().map(|entry| entry.id);
        paged.extend(page.items);
        if !page.has_more {
            break;
        }
    }
    assert_eq!(paged, all, "the pages cover every row once, by id");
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

/// Keys that differ only in case: under `MySQL`'s default collation (`utf8mb4_0900_ai_ci`, the
/// table's natural one) they name one row, so a write or a seed under the other spelling is a
/// conflict that changes nothing; on `PostgreSQL` and `SQLite` they are two rows.
async fn key_spellings(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    let stored = store
        .upsert(SystemConfigUpsert {
            visibility: Some(ConfigVisibility::Public),
            updated_by: Some(42),
            ..upsert("SITE_NAME", "operator value")
        })
        .await
        .expect("an uppercase custom row");
    let custom = store
        .upsert(upsert("Custom.Key", "first"))
        .await
        .expect("custom");
    let other_spelling = store.upsert(upsert("custom.key", "second")).await;
    let seeded = store.ensure_defaults().await;
    if backend_is_mysql(backend) {
        assert!(
            matches!(
                &other_spelling,
                Err(SystemConfigStoreError::KeySpellingConflict { key, existing_key })
                    if key == "custom.key" && existing_key == "Custom.Key"
            ),
            "{other_spelling:?}"
        );
        assert!(
            matches!(
                &seeded,
                Err(SystemConfigStoreError::KeySpellingConflict { key, existing_key })
                    if key == "site_name" && existing_key == "SITE_NAME"
            ),
            "{seeded:?}"
        );
        assert_eq!(
            store.list_all().await.expect("list"),
            [stored, custom],
            "a conflicting write or seed changes nothing"
        );
    } else {
        assert_eq!(other_spelling.expect("a second row").key, "custom.key");
        seeded.expect("seed");
        assert_eq!(store.list_all().await.expect("list").len(), 5);
        assert_eq!(store.find("SITE_NAME").await.expect("find"), Some(stored));
        assert_eq!(store.find("Custom.Key").await.expect("find"), Some(custom));
    }
    database.cleanup().await;
}

fn backend_is_mysql(backend: Backend) -> bool {
    match backend {
        Backend::Sqlite => false,
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => false,
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => true,
    }
}

// --- Locks (#172 D3) --------------------------------------------------------------------------

const LOCKED_KEY: &str = "custom.limit";

/// Queries that show a contender waiting for the holder's lock on `PostgreSQL` and `MySQL`.
/// `SQLite` has no such view (the contender waits in its busy handler), so there the contender
/// must not finish within a bounded window instead.
struct LockWaitProbe {
    holder_id_sql: &'static str,
    /// `{holder}` is replaced by the holder's connection id.
    blocked_by_holder_sql: &'static str,
}

fn lock_wait_probe(backend: Backend) -> Option<LockWaitProbe> {
    match backend {
        Backend::Sqlite => None,
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => Some(LockWaitProbe {
            holder_id_sql: "SELECT pg_backend_pid()::bigint",
            blocked_by_holder_sql: "SELECT COUNT(*)::bigint FROM pg_stat_activity \
                                    WHERE {holder} = ANY(pg_blocking_pids(pid))",
        }),
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => Some(LockWaitProbe {
            holder_id_sql: "SELECT CAST(CONNECTION_ID() AS SIGNED)",
            blocked_by_holder_sql: "SELECT CAST(COUNT(*) AS SIGNED) FROM sys.innodb_lock_waits \
                                    WHERE blocking_pid = {holder}",
        }),
    }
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

/// Waits until `contender` is seen waiting on the holder (`holder_id`, through `probe` on `db`),
/// or, without a probe, until a bounded window passes; panics if it finishes first.
async fn wait_until_blocked<F>(
    db: &DatabaseConnection,
    probe: Option<&LockWaitProbe>,
    holder_id: Option<i64>,
    contender: &mut F,
) where
    F: Future + Unpin,
    F::Output: std::fmt::Debug,
{
    let Some(probe) = probe else {
        tokio::select! {
            result = contender => {
                panic!("the contender locked while the holder held the lock: {result:?}")
            }
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        return;
    };
    let sql = probe.blocked_by_holder_sql.replace(
        "{holder}",
        &holder_id.expect("the holder's connection id").to_string(),
    );
    loop {
        let blocked = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            scalar(db, &sql).await > 0
        };
        tokio::select! {
            result = &mut *contender => {
                panic!("the contender locked while the holder held the lock: {result:?}")
            }
            blocked = blocked => if blocked { return; }
        }
    }
}

/// Locks `LOCKED_KEY` in a transaction on `db`, in a task of its own (another process, in effect):
/// once locked it sends its connection id (through `probe`, if any) on `locked`, waits for
/// `release`, writes `write` if given, and commits. Returns the row it locked.
fn spawn_holder(
    db: DatabaseConnection,
    store: SystemConfigStore,
    probe: Option<&'static str>,
    write: Option<&'static str>,
    locked: oneshot::Sender<Option<i64>>,
    release: oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<Result<SystemConfigEntry, SystemConfigStoreError>> {
    tokio::spawn(async move {
        with_transaction(&db, async |txn| {
            let seen = store.lock_key_in(txn, LOCKED_KEY).await?;
            let holder_id = match probe {
                Some(sql) => Some(scalar(txn, sql).await),
                None => None,
            };
            locked.send(holder_id).expect("the test waits for the lock");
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
/// contender on another connection locks the same key: it waits (the server shows it blocked by
/// the holder; on `SQLite` it does not finish while the holder is open), and once the holder
/// commits its lock returns the committed value, never the one the holder replaced.
async fn a_second_holder_waits_and_reads_the_committed_value(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store
        .upsert(upsert(LOCKED_KEY, "before"))
        .await
        .expect("row");
    let second = database.second_connection().await;
    let probe = lock_wait_probe(backend);
    let (locked_tx, locked) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let holder = spawn_holder(
        database.db.clone(),
        store.clone(),
        probe.as_ref().map(|probe| probe.holder_id_sql),
        Some("decided by the holder"),
        locked_tx,
        release_rx,
    );
    let contender = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        let holder_id = locked.await.expect("the holder locked");
        let attempt = with_transaction(&second, async |txn| {
            store.lock_key_in(txn, LOCKED_KEY).await
        });
        tokio::pin!(attempt);
        wait_until_blocked(&database.db, probe.as_ref(), holder_id, &mut attempt).await;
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
    database.cleanup().await;
}

/// With a short lock wait the contender fails with a retryable lock timeout (structured, from
/// the driver's error code) and the holder is unaffected.
async fn a_short_lock_wait_fails_with_a_lock_timeout(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, SEED_CONFIG).await;
    store
        .upsert(upsert(LOCKED_KEY, "before"))
        .await
        .expect("row");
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
        None,
        None,
        locked_tx,
        release_rx,
    );
    let contender = tokio::time::timeout(COORDINATION_TIMEOUT, async {
        locked.await.expect("the holder locked");
        let result = with_transaction(&impatient, async |txn| {
            store.lock_key_in(txn, LOCKED_KEY).await
        })
        .await;
        release.send(()).expect("the holder waits");
        result
    })
    .await
    .expect("the contender should finish");
    tokio::time::timeout(COORDINATION_TIMEOUT, holder)
        .await
        .expect("the holder should finish")
        .expect("holder task")
        .expect("the holder commits");
    let error = contender.expect_err("the contender gives up");
    let SystemConfigStoreError::Database(database_error) = &error else {
        panic!("expected a database error, got {error:?}");
    };
    assert_eq!(
        database_error.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout),
        "{database_error:?}"
    );
    assert!(database_error.is_retryable());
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
        DatabaseBackend::Sqlite => &[
            "CREATE TRIGGER reject_write BEFORE UPDATE ON aster_forge_system_config \
             BEGIN SELECT RAISE(ABORT, 'write rejected'); END",
        ],
        DatabaseBackend::Postgres => &[
            "CREATE FUNCTION reject_write() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'write rejected'; END $$ LANGUAGE plpgsql",
            "CREATE TRIGGER reject_write BEFORE UPDATE ON aster_forge_system_config \
             FOR EACH ROW EXECUTE FUNCTION reject_write()",
        ],
        _ => &[
            "CREATE TRIGGER reject_write BEFORE UPDATE ON aster_forge_system_config \
             FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'write rejected'",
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
        self.db()
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT value FROM product_audit",
            ))
            .await
            .expect("audit rows")
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).expect("value"))
            .collect()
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
                    ConfigValue::REDACTED.into(),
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
        Err(ConfigCoreError::notification("test transport failure"))
    }

    async fn subscribe(&self) -> aster_forge_config::Result<ConfigNotification> {
        Err(ConfigCoreError::notification("unused subscription"))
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
    assert!(
        subscription
            .recv()
            .now_or_never()
            .expect("published")
            .is_ok()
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
    transactional_writes(backend).await;
    key_spellings(backend).await;
    a_second_holder_waits_and_reads_the_committed_value(backend).await;
    a_short_lock_wait_fails_with_a_lock_timeout(backend).await;
}

/// The write-boundary scenarios, on one migrated database.
async fn write_boundary(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = migrated(&database, WRITE_CONFIG).await;
    writes_are_verbatim(&database.db, &store).await;
    validation_failures_change_nothing(&database.db, &store).await;
    failures_stay_inside_the_transaction(&database.db, &store).await;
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
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_system_config_table() {
    every_scenario(Backend::MySql).await;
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
