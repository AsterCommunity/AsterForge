use crate::ExecuteSql as _;
use sea_orm::{Database, DatabaseConnection};

use aster_forge_utils::reverse_dns::ReverseDns;

use super::{
    ForgeReady, ForgeStore, PacketTooSmall, SchemaCheckError, SchemaGap, SchemaOutdated,
    SchemaPreflight, SchemaPreflightError, StoreNotReady, TableSpec, Verified, verify,
};

mod tokens {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "t_tokens")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub purpose: String,
        pub holder: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The same table as `tokens`, without `holder`: a narrower verified set.
mod tokens_narrow {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "t_tokens")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub purpose: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod cooldowns {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "t_cooldowns")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub available_at: i64,
        pub holder: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// A store over one table, with a required construction input.
#[derive(Debug)]
struct Tokens {
    db: DatabaseConnection,
    limit: u8,
}

impl ForgeStore for Tokens {
    const DOMAIN: ReverseDns = ReverseDns::new("com.example.tokens");
    type Config = u8;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<tokens::Entity>()]
    }

    fn assemble(proof: Verified<Self>, limit: u8) -> Self {
        Self {
            db: proof.into_parts().0,
            limit,
        }
    }
}

/// A store over two tables, checked in that order.
#[derive(Debug)]
struct Cooldowns;

impl ForgeStore for Cooldowns {
    const DOMAIN: ReverseDns = ReverseDns::new("com.example.cooldowns");
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![
            TableSpec::of::<cooldowns::Entity>(),
            TableSpec::of::<tokens::Entity>(),
        ]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        drop(proof.into_parts());
        Self
    }
}

const TOKENS: &str = "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text, holder text)";
const COOLDOWNS: &str =
    "CREATE TABLE t_cooldowns (id integer PRIMARY KEY, available_at integer, holder text)";

async fn memory() -> DatabaseConnection {
    Database::connect("sqlite::memory:").await.unwrap()
}

async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql).await.unwrap();
}

fn check_gaps(error: SchemaCheckError) -> SchemaOutdated {
    match error {
        SchemaCheckError::SchemaOutdated(outdated) => outdated,
        SchemaCheckError::NotUtf8(not_utf8) => panic!("not UTF-8: {not_utf8}"),
        SchemaCheckError::Catalog(error) => panic!("catalog error: {error}"),
    }
}

fn preflight_gaps(error: SchemaPreflightError) -> SchemaOutdated {
    match error {
        SchemaPreflightError::Check(error) => check_gaps(error),
        SchemaPreflightError::DuplicateStore(name) => panic!("duplicate store {name}"),
    }
}

/// The gap of one table that no entity maps.
async fn gap_of(
    db: &DatabaseConnection,
    table: &'static str,
    columns: &[&'static str],
) -> Option<SchemaGap> {
    let spec = TableSpec {
        table,
        columns: columns.to_vec(),
    };
    super::catalog::inspect(db, &[spec])
        .await
        .unwrap()
        .gaps
        .pop()
}

fn columns(table: &'static str, columns: &[&'static str]) -> SchemaGap {
    SchemaGap::Columns {
        table,
        columns: columns.to_vec(),
    }
}

async fn ready_for(db: &DatabaseConnection, tables: Vec<TableSpec>) -> ForgeReady {
    verify(
        db,
        tables,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect("the tables match")
}

struct Wide;

impl ForgeStore for Wide {
    const DOMAIN: ReverseDns = ReverseDns::new("com.example.wide");
    const MIN_ALLOWED_PACKET: u64 = 2048;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        Vec::new()
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        drop(proof.into_parts());
        Self
    }
}

/// A store's minimum is its own: the smallest allowed limit connects, one byte less is refused
/// with the variable and both values, and a backend without the limit has nothing to check.
#[tokio::test]
async fn a_packet_limit_below_the_stores_minimum_is_refused() {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    let mut ready = ready_for(&db, Vec::new()).await;
    for accepted in [None, Some(2048)] {
        ready.max_allowed_packet = accepted;
        assert!(Wide::connect(&ready).is_ok(), "{accepted:?}");
    }
    ready.max_allowed_packet = Some(2047);
    let Err(refused) = Wide::connect(&ready) else {
        panic!("2047 bytes are too few")
    };
    assert_eq!(
        refused.packet_too_small(),
        Some(PacketTooSmall {
            max_allowed_packet: 2047,
            minimum: 2048,
        })
    );
    let shown = refused.to_string();
    assert!(
        shown.ends_with(
            "a MySQL max_allowed_packet of at least 2048 bytes, and the server has 2047"
        ),
        "{shown}"
    );
}

#[test]
fn table_specs_read_names_from_the_entity() {
    let spec = TableSpec::of::<tokens::Entity>();
    assert_eq!(spec.table(), "t_tokens");
    assert_eq!(spec.columns(), ["id", "purpose", "holder"]);
    let tables: Vec<&str> = Cooldowns::tables().iter().map(TableSpec::table).collect();
    assert_eq!(tables, ["t_cooldowns", "t_tokens"]);
}

/// Zero sets: an empty verification is ready, verifies nothing, and connects no store.
#[tokio::test]
async fn an_empty_verification_is_ready_but_connects_no_store() {
    let db = memory().await;
    let ready = ready_for(&db, Vec::new()).await;
    assert_eq!(ready.tables(), []);
    let error = Tokens::connect_with(&ready, 1).expect_err("t_tokens was not verified");
    assert_eq!(error.unverified(), [SchemaGap::Table("t_tokens")]);
}

/// A missing table, one missing column and several missing columns are each reported by
/// name, in the order of the specs.
#[tokio::test]
async fn verification_reports_every_gap_in_check_order() {
    let db = memory().await;
    let error = verify(
        &db,
        Cooldowns::tables(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("no tables");
    assert_eq!(
        check_gaps(error).gaps(),
        [
            SchemaGap::Table("t_cooldowns"),
            SchemaGap::Table("t_tokens")
        ]
    );

    execute(
        &db,
        "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text)",
    )
    .await;
    execute(&db, "CREATE TABLE t_cooldowns (id integer PRIMARY KEY)").await;
    let error = verify(
        &db,
        Cooldowns::tables(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("missing columns");
    let outdated = check_gaps(error);
    assert_eq!(
        outdated.gaps(),
        [
            columns("t_cooldowns", &["available_at", "holder"]),
            columns("t_tokens", &["holder"]),
        ]
    );
    assert_eq!(
        outdated.to_string(),
        "the database lacks Forge-owned schema: \
             columns [\"available_at\", \"holder\"] of table `t_cooldowns`; \
             columns [\"holder\"] of table `t_tokens` (run the Forge migrations)"
    );
}

/// Specs of one table are merged and the table is read once: one gap per table, with the
/// union of the columns, and one merged spec in the verified set.
#[tokio::test]
async fn specs_of_one_table_are_merged_into_one_check() {
    let db = memory().await;
    let specs = || {
        vec![
            TableSpec::of::<tokens_narrow::Entity>(),
            TableSpec::of::<cooldowns::Entity>(),
            TableSpec::of::<tokens::Entity>(),
            TableSpec::of::<tokens::Entity>(),
        ]
    };
    let error = verify(
        &db,
        specs(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("no tables");
    assert_eq!(
        check_gaps(error).gaps(),
        [
            SchemaGap::Table("t_tokens"),
            SchemaGap::Table("t_cooldowns")
        ]
    );
    execute(
        &db,
        "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text)",
    )
    .await;
    execute(&db, COOLDOWNS).await;
    let error = verify(
        &db,
        specs(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("holder is missing");
    assert_eq!(check_gaps(error).gaps(), [columns("t_tokens", &["holder"])]);
    execute(&db, "ALTER TABLE t_tokens ADD COLUMN holder text").await;
    let ready = ready_for(&db, specs()).await;
    let tables: Vec<(&str, &[&str])> = ready
        .tables()
        .iter()
        .map(|spec| (spec.table(), spec.columns()))
        .collect();
    assert_eq!(
        tables,
        [
            ("t_tokens", &["id", "purpose", "holder"][..]),
            ("t_cooldowns", &["id", "available_at", "holder"][..]),
        ]
    );
}

/// Every store whose tables are in the verified set connects over the verified connection.
#[tokio::test]
async fn every_store_in_the_verified_set_connects() {
    let db = memory().await;
    execute(&db, TOKENS).await;
    execute(&db, COOLDOWNS).await;
    let ready = ready_for(&db, Cooldowns::tables()).await;
    let tokens = Tokens::connect_with(&ready, 1).expect("t_tokens is verified");
    Cooldowns::connect(&ready).expect("both tables are verified");
    tokens
        .db
        .execute_sql("INSERT INTO t_tokens (purpose) VALUES ('x')")
        .await
        .expect("the store uses the verified connection");
}

/// `connect_with` hands the configuration to `assemble`; a store with `Config = ()` uses the
/// short `connect`.
#[tokio::test]
async fn connect_with_passes_the_configuration_and_connect_needs_none() {
    let db = memory().await;
    execute(&db, TOKENS).await;
    execute(&db, COOLDOWNS).await;
    let ready = ready_for(&db, Cooldowns::tables()).await;
    for limit in [0, 7, u8::MAX] {
        let tokens = Tokens::connect_with(&ready, limit).expect("t_tokens is verified");
        assert_eq!(tokens.limit, limit);
    }
    Cooldowns::connect(&ready).expect("no configuration");
    Cooldowns::connect_with(&ready, ()).expect("the long form works too");
}

/// `connect` checks the verified set in memory: with the pool closed, a store whose tables
/// are in the set still connects, and one whose table is absent fails naming the store and
/// that table, without a catalog error.
#[tokio::test]
async fn connect_checks_the_verified_set_without_touching_the_database() {
    let db = memory().await;
    execute(&db, TOKENS).await;
    let ready = ready_for(&db, Tokens::tables()).await;
    db.close().await.unwrap();

    Tokens::connect_with(&ready, 1).expect("no database access needed");
    let error = Cooldowns::connect(&ready).expect_err("t_cooldowns was not verified");
    assert!(error.store().ends_with("Cooldowns"), "{}", error.store());
    assert_eq!(error.domain().as_str(), "com.example.cooldowns");
    assert_eq!(error.unverified(), [SchemaGap::Table("t_cooldowns")]);
    assert_eq!(
        error.to_string(),
        format!(
            "store {} (domain `com.example.cooldowns`) requires table `t_cooldowns`, which \
                 was not verified — extend `com.example.cooldowns`'s migrations, or require the \
                 store in the schema preflight",
            std::any::type_name::<Cooldowns>()
        )
    );
}

/// Columns the verified set did not check are not ready, even when the table is.
#[tokio::test]
async fn columns_outside_the_verified_set_are_not_ready() {
    let db = memory().await;
    execute(&db, TOKENS).await;
    let ready = ready_for(&db, vec![TableSpec::of::<tokens_narrow::Entity>()]).await;
    assert_eq!(
        Tokens::connect_with(&ready, 1).expect_err("holder was not checked"),
        StoreNotReady {
            store: std::any::type_name::<Tokens>(),
            domain: ReverseDns::new("com.example.tokens"),
            unverified: vec![columns("t_tokens", &["holder"])],
            packet_too_small: None,
        }
    );
}

/// A preflight with no store verifies nothing, even on an empty database.
#[tokio::test]
async fn an_empty_preflight_is_ready() {
    let ready = SchemaPreflight::new(
        &memory().await,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .run()
    .await
    .expect("nothing to check");
    assert_eq!(ready.tables(), []);
}

/// One store: its gaps, then a ready set it connects from.
#[tokio::test]
async fn a_one_store_preflight_verifies_that_store() {
    let db = memory().await;
    let error = SchemaPreflight::new(
        &db,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .require::<Tokens>()
    .run()
    .await
    .expect_err("no table");
    assert_eq!(preflight_gaps(error).gaps(), [SchemaGap::Table("t_tokens")]);
    execute(&db, TOKENS).await;
    let ready = SchemaPreflight::new(
        &db,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .require::<Tokens>()
    .run()
    .await
    .expect("the table matches the entity");
    Tokens::connect_with(&ready, 1).expect("tokens");
    Cooldowns::connect(&ready).expect_err("cooldowns was not required");
}

/// Several stores: one error with every gap of every store, in the order the stores were
/// required (not by name), and a ready set once every table matches.
#[tokio::test]
async fn the_gaps_of_every_required_store_land_in_one_error_in_require_order() {
    let db = memory().await;
    execute(
        &db,
        "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text)",
    )
    .await;
    let error = SchemaPreflight::new(
        &db,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .require::<Tokens>()
    .require::<Cooldowns>()
    .run()
    .await
    .expect_err("gaps in both stores");
    assert_eq!(
        preflight_gaps(error).gaps(),
        [
            columns("t_tokens", &["holder"]),
            SchemaGap::Table("t_cooldowns"),
        ]
    );
    let error = SchemaPreflight::new(
        &db,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .require::<Cooldowns>()
    .require::<Tokens>()
    .run()
    .await
    .expect_err("gaps in both stores");
    assert_eq!(
        preflight_gaps(error).gaps(),
        [
            SchemaGap::Table("t_cooldowns"),
            columns("t_tokens", &["holder"]),
        ]
    );

    execute(&db, "ALTER TABLE t_tokens ADD COLUMN holder text").await;
    execute(&db, COOLDOWNS).await;
    let ready = SchemaPreflight::new(
        &db,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .require::<Tokens>()
    .require::<Cooldowns>()
    .run()
    .await
    .expect("no gap left");
    Tokens::connect_with(&ready, 1).expect("tokens");
    Cooldowns::connect(&ready).expect("cooldowns");
}

/// Requiring a store twice is an assembly error, reported before any catalog query (the
/// pool here is closed, so a query would fail with `Catalog`).
#[tokio::test]
async fn requiring_a_store_twice_fails_before_reading_the_catalog() {
    let db = memory().await;
    db.clone().close().await.unwrap();
    let error = SchemaPreflight::new(
        &db,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .require::<Tokens>()
    .require::<Cooldowns>()
    .require::<Tokens>()
    .run()
    .await
    .expect_err("tokens twice");
    assert!(
        matches!(error, SchemaPreflightError::DuplicateStore(name) if name.ends_with("Tokens")),
        "{error:?}"
    );
    assert!(error.to_string().contains("twice"), "{error}");
}

/// A failed catalog query is not a schema gap, and its message does not carry driver text.
#[tokio::test]
async fn a_failed_catalog_query_is_reported_without_driver_text() {
    let db = memory().await;
    db.clone().close().await.unwrap();
    let error = verify(
        &db,
        Tokens::tables(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("closed pool");
    assert!(matches!(error, SchemaCheckError::Catalog(_)), "{error:?}");
    assert_eq!(
        error.to_string(),
        "the Forge schema check could not read the database catalog"
    );
    assert!(std::error::Error::source(&error).is_some());

    let error = SchemaPreflight::new(
        &db,
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .require::<Tokens>()
    .run()
    .await
    .expect_err("closed pool");
    assert!(
        matches!(
            error,
            SchemaPreflightError::Check(SchemaCheckError::Catalog(_))
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "the Forge schema check could not read the database catalog"
    );
}

/// On `SQLite` the object unqualified SQL resolves must be a table: a same-named view is
/// not, a temp table shadowing a main view is, and a temp view shadowing a main table is not.
#[tokio::test]
async fn sqlite_table_check_rejects_a_view_of_the_same_name() {
    let db = memory().await;
    execute(
        &db,
        "CREATE TABLE backing (id integer PRIMARY KEY, purpose text, holder text); \
             CREATE VIEW t_tokens AS SELECT id, purpose, holder FROM backing; \
             CREATE VIEW shadowed AS SELECT id FROM backing; \
             CREATE TEMP TABLE shadowed (a integer, b integer); \
             CREATE TABLE hidden (a integer, b integer); \
             CREATE TEMP VIEW hidden AS SELECT id AS a, purpose AS b FROM backing;",
    )
    .await;
    let error = verify(
        &db,
        Tokens::tables(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("a view is not the table");
    assert_eq!(check_gaps(error).gaps(), [SchemaGap::NotATable("t_tokens")]);
    assert_eq!(gap_of(&db, "shadowed", &["a", "b"]).await, None);
    assert_eq!(
        gap_of(&db, "hidden", &["a", "b"]).await,
        Some(SchemaGap::NotATable("hidden"))
    );
}

/// Without `temp` or `main` objects, unqualified SQL resolves the earliest attached schema:
/// a view there hides a later table of the same name, and a table there wins over a later
/// view.
#[tokio::test]
async fn sqlite_table_check_follows_the_attach_order() {
    let db = memory().await;
    execute(
        &db,
        "ATTACH DATABASE ':memory:' AS early; \
             ATTACH DATABASE ':memory:' AS late; \
             CREATE TABLE early.backing (id integer PRIMARY KEY, purpose text, holder text); \
             CREATE VIEW early.t_tokens AS SELECT id, purpose, holder FROM backing; \
             CREATE TABLE late.t_tokens (id integer PRIMARY KEY, purpose text, holder text); \
             CREATE TABLE early.t_cooldowns (id integer PRIMARY KEY, available_at integer, \
             holder text); \
             CREATE TABLE late.cooldown_backing (id integer PRIMARY KEY, available_at integer, \
             holder text); \
             CREATE VIEW late.t_cooldowns AS SELECT id, available_at, holder \
             FROM cooldown_backing;",
    )
    .await;
    let error = verify(
        &db,
        Tokens::tables(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("the earlier attached view is what the store would read");
    assert_eq!(check_gaps(error).gaps(), [SchemaGap::NotATable("t_tokens")]);
    assert_eq!(
        gap_of(&db, "t_cooldowns", &["id", "available_at", "holder"]).await,
        None,
        "the earlier attached table is what the store would read"
    );
}

/// A temporary view shadowing a migrated table is reported as shadowing, with advice to look
/// at same-named objects, not to run the migrations again.
#[tokio::test]
async fn a_shadowing_view_is_reported_as_such() {
    let db = memory().await;
    execute(&db, TOKENS).await;
    execute(
        &db,
        "CREATE TEMP VIEW t_tokens AS SELECT 1 AS id, 'x' AS purpose, NULL AS holder",
    )
    .await;
    let outdated = check_gaps(
        verify(
            &db,
            Tokens::tables(),
            crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
        )
        .await
        .expect_err("the temp view shadows the table"),
    );
    assert_eq!(outdated.gaps(), [SchemaGap::NotATable("t_tokens")]);
    let message = outdated.to_string();
    assert_eq!(
        message,
        "the database lacks Forge-owned schema: `t_tokens` resolves to a view or another \
             object that is not a table (a same-named object shadows a table: check the current \
             database, the search path and same-named views or temporary objects)"
    );
    assert!(!message.contains("run the Forge migrations"), "{message}");

    // Together with a real gap, both hints appear.
    let outdated = check_gaps(
        verify(
            &db,
            Cooldowns::tables(),
            crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
        )
        .await
        .expect_err("cooldowns is missing too"),
    );
    assert_eq!(
        outdated.gaps(),
        [
            SchemaGap::Table("t_cooldowns"),
            SchemaGap::NotATable("t_tokens")
        ]
    );
    let message = outdated.to_string();
    assert!(message.contains("(run the Forge migrations)"), "{message}");
    assert!(message.contains("shadows a table"), "{message}");
}

/// `SQLite` generated columns are columns: present ones pass, missing ones are still gaps.
#[tokio::test]
async fn sqlite_generated_columns_count_as_present() {
    let db = memory().await;
    execute(
        &db,
        "CREATE TABLE t_tokens (id integer PRIMARY KEY, purpose text, \
             holder text GENERATED ALWAYS AS (upper(purpose)) VIRTUAL)",
    )
    .await;
    ready_for(&db, Tokens::tables()).await;
    execute(
        &db,
        "CREATE TABLE t_cooldowns (id integer PRIMARY KEY, \
             holder text GENERATED ALWAYS AS ('x') STORED)",
    )
    .await;
    let error = verify(
        &db,
        Cooldowns::tables(),
        crate::clock::Clock::new(std::sync::Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect_err("available_at is missing");
    assert_eq!(
        check_gaps(error).gaps(),
        [columns("t_cooldowns", &["available_at"])]
    );
}

mod missing_tables;
