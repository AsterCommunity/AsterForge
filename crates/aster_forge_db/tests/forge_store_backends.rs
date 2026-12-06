//! Real-driver coverage for the `ForgeStore` schema check and the schema preflight.
//!
//! `SQLite` is covered by the schema module's unit tests. Here `PostgreSQL` and `MySQL` prove the
//! same contract against their catalogs: gaps by name in a stable order, a same-named view is not
//! the table (and is reported as such), a partitioned `PostgreSQL` table is, and the table is resolved exactly as the
//! store's unqualified SQL resolves it (the `PostgreSQL` search path, the current `MySQL`
//! database). The tables are test tables created with plain SQL, not Forge tables.

use aster_forge_db::ExecuteSql as _;
use std::sync::OnceLock;

use aster_forge_db::schema::verify;
use aster_forge_db::{
    DatabaseConfig, ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
    TableSpec, Verified,
};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm::DatabaseConnection;

mod tokens {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "forge_store_tokens")]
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

mod cooldowns {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "forge_store_cooldowns")]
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

#[derive(Debug)]
struct Tokens;

impl ForgeStore for Tokens {
    const DOMAIN: ReverseDns = ReverseDns::new("com.example.tokens");
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<tokens::Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        drop(proof.into_parts());
        Self
    }
}

#[derive(Debug)]
struct Cooldowns;

impl ForgeStore for Cooldowns {
    const DOMAIN: ReverseDns = ReverseDns::new("com.example.cooldowns");
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<cooldowns::Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        drop(proof.into_parts());
        Self
    }
}

const TOKENS: &str = "forge_store_tokens";
const COOLDOWNS: &str = "forge_store_cooldowns";

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-forge-store"))
}

/// Opens the writer only, as these tests need a bare connection.
async fn pool(url: &str) -> DatabaseConnection {
    aster_forge_db::Database::connect(&DatabaseConfig {
        url: url.into(),
        pool_size: 4,
        retry_count: 0,
    })
    .open()
    .await
    .map(|handles| handles.writer().clone())
    .expect("test database should connect")
}

async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

async fn verify_gaps(db: &DatabaseConnection, tables: Vec<TableSpec>) -> Vec<SchemaGap> {
    match verify(db, tables).await {
        Err(SchemaCheckError::SchemaOutdated(outdated)) => outdated.gaps().to_vec(),
        other => panic!("schema gaps expected: {other:?}"),
    }
}

async fn preflight_gaps(db: &DatabaseConnection) -> Vec<SchemaGap> {
    match SchemaPreflight::new(db)
        .require::<Tokens>()
        .require::<Cooldowns>()
        .run()
        .await
    {
        Err(SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated))) => {
            outdated.gaps().to_vec()
        }
        other => panic!("schema gaps expected: {other:?}"),
    }
}

fn columns(table: &'static str, columns: &[&'static str]) -> SchemaGap {
    SchemaGap::Columns {
        table,
        columns: columns.to_vec(),
    }
}

/// Missing tables, then missing columns (one in one store, several in the other), then a
/// complete schema; every step through `connect` and through the preflight.
async fn assert_gaps_then_a_complete_schema(db: &DatabaseConnection) {
    assert_eq!(
        preflight_gaps(db).await,
        [SchemaGap::Table(TOKENS), SchemaGap::Table(COOLDOWNS)]
    );
    assert_eq!(
        verify_gaps(db, Tokens::tables()).await,
        [SchemaGap::Table(TOKENS)]
    );

    execute(
        db,
        "CREATE TABLE forge_store_tokens (id BIGINT PRIMARY KEY, purpose VARCHAR(64) NOT NULL)",
    )
    .await;
    execute(
        db,
        "CREATE TABLE forge_store_cooldowns (id BIGINT PRIMARY KEY)",
    )
    .await;
    assert_eq!(
        preflight_gaps(db).await,
        [
            columns(TOKENS, &["holder"]),
            columns(COOLDOWNS, &["available_at", "holder"]),
        ]
    );
    assert_eq!(
        verify_gaps(db, Cooldowns::tables()).await,
        [columns(COOLDOWNS, &["available_at", "holder"])]
    );

    execute(
        db,
        "ALTER TABLE forge_store_tokens ADD COLUMN holder VARCHAR(64)",
    )
    .await;
    execute(
        db,
        "ALTER TABLE forge_store_cooldowns ADD COLUMN available_at BIGINT NOT NULL, \
         ADD COLUMN holder VARCHAR(64) NOT NULL",
    )
    .await;
    let ready = SchemaPreflight::new(db)
        .require::<Tokens>()
        .require::<Cooldowns>()
        .run()
        .await
        .expect("no gap left");
    Tokens::connect(&ready).expect("tokens");
    Cooldowns::connect(&ready).expect("cooldowns");
}

/// A view with the table's name and columns is not the table.
async fn assert_a_same_named_view_is_not_the_table(db: &DatabaseConnection) {
    execute(
        db,
        "ALTER TABLE forge_store_tokens RENAME TO forge_store_tokens_backing",
    )
    .await;
    execute(
        db,
        "CREATE VIEW forge_store_tokens AS \
         SELECT id, purpose, holder FROM forge_store_tokens_backing",
    )
    .await;
    assert_eq!(
        verify_gaps(db, Tokens::tables()).await,
        [SchemaGap::NotATable(TOKENS)]
    );
    assert_eq!(preflight_gaps(db).await, [SchemaGap::NotATable(TOKENS)]);
    execute(db, "DROP VIEW forge_store_tokens").await;
    execute(
        db,
        "ALTER TABLE forge_store_tokens_backing RENAME TO forge_store_tokens",
    )
    .await;
    verify(db, Tokens::tables()).await.expect("the table again");
}

/// A partitioned table is a table.
async fn assert_a_partitioned_table_is_a_table_postgres(db: &DatabaseConnection) {
    execute(db, "DROP TABLE forge_store_cooldowns").await;
    execute(
        db,
        "CREATE TABLE forge_store_cooldowns (id BIGINT NOT NULL, available_at BIGINT NOT NULL, \
         holder VARCHAR(64) NOT NULL) PARTITION BY RANGE (id)",
    )
    .await;
    verify(db, Cooldowns::tables())
        .await
        .expect("a partitioned table is a table");
}

fn set_search_path(path: &str) -> String {
    format!(
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET search_path = {path}', \
         current_database()); END $$"
    )
}

/// The check follows the pool's search path: a table only in a schema off the path is missing,
/// and found once the path includes that schema.
async fn assert_the_check_follows_the_search_path(db: &DatabaseConnection, url: &str) {
    execute(db, "CREATE SCHEMA off_path").await;
    execute(
        db,
        "CREATE TABLE off_path.forge_store_tokens (id BIGINT PRIMARY KEY, \
         purpose VARCHAR(64) NOT NULL, holder VARCHAR(64))",
    )
    .await;
    execute(db, "DROP TABLE forge_store_tokens").await;
    let default_path = pool(url).await;
    assert_eq!(
        verify_gaps(&default_path, Tokens::tables()).await,
        [SchemaGap::Table(TOKENS)]
    );
    default_path.close().await.expect("close");

    execute(db, &set_search_path("off_path, public")).await;
    let off_path_first = pool(url).await;
    verify(&off_path_first, Tokens::tables())
        .await
        .expect("found through the search path");
    SchemaPreflight::new(&off_path_first)
        .require::<Tokens>()
        .require::<Cooldowns>()
        .run()
        .await
        .expect("tokens through the search path, cooldowns in public");
    off_path_first.close().await.expect("close");
    execute(
        db,
        "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I RESET search_path', current_database()); \
         END $$",
    )
    .await;
}

/// The check reads the pool's current database only: the table in another database on the
/// same server does not count.
async fn assert_the_check_reads_the_current_database_mysql(
    container: &MysqlTestContainer,
    db: &DatabaseConnection,
) {
    let other = create_mysql_database(container).await;
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    execute(
        &root,
        &format!(
            "CREATE TABLE `{other}`.forge_store_tokens (id BIGINT PRIMARY KEY, \
             purpose VARCHAR(64) NOT NULL, holder VARCHAR(64))"
        ),
    )
    .await;
    root.close().await.expect("close root");
    execute(db, "DROP TABLE forge_store_tokens").await;
    assert_eq!(
        verify_gaps(db, Tokens::tables()).await,
        [SchemaGap::Table(TOKENS)]
    );
    // The columns are read from the current database too: the complete table elsewhere does
    // not hide a column missing here.
    execute(
        db,
        "CREATE TABLE forge_store_tokens (id BIGINT PRIMARY KEY, purpose VARCHAR(64) NOT NULL)",
    )
    .await;
    assert_eq!(
        verify_gaps(db, Tokens::tables()).await,
        [columns(TOKENS, &["holder"])]
    );
    execute(
        db,
        "ALTER TABLE forge_store_tokens ADD COLUMN holder VARCHAR(64)",
    )
    .await;
    verify(db, Tokens::tables())
        .await
        .expect("the current database's table is complete");
    drop_mysql_database(container, &other).await;
}

/// `MySQL` databases are process-scoped resources with unique names.
async fn create_mysql_database(container: &MysqlTestContainer) -> String {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!(
        "forge_store_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    container.remember_resource(&name);
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    execute(&root, &format!("CREATE DATABASE `{name}`")).await;
    root.close().await.expect("close root");
    name
}

async fn drop_mysql_database(container: &MysqlTestContainer, name: &str) {
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    execute(&root, &format!("DROP DATABASE IF EXISTS `{name}`")).await;
    root.close().await.expect("close root");
    container.forget_resource(name);
}

#[tokio::test]
async fn postgres_forge_store_schema_check() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_store").await;
    let db = pool(database.url()).await;

    assert_gaps_then_a_complete_schema(&db).await;
    assert_a_same_named_view_is_not_the_table(&db).await;
    assert_a_partitioned_table_is_a_table_postgres(&db).await;
    assert_the_check_follows_the_search_path(&db, database.url()).await;

    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_forge_store_schema_check() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = create_mysql_database(&container).await;
    let db = pool(&container.database_url(&name)).await;

    assert_gaps_then_a_complete_schema(&db).await;
    assert_a_same_named_view_is_not_the_table(&db).await;
    assert_the_check_reads_the_current_database_mysql(&container, &db).await;

    db.close().await.expect("close");
    drop_mysql_database(&container, &name).await;
}
