//! Real-driver coverage for the `ForgeStore` schema check and the schema preflight.
//!
//! `SQLite` is covered by the schema module's unit tests. Here `PostgreSQL` and `MySQL` prove the
//! same contract against their catalogs: gaps by name in a stable order, a same-named view is not
//! the table (and is reported as such), a partitioned `PostgreSQL` table is, and the table is resolved exactly as the
//! store's unqualified SQL resolves it (the `PostgreSQL` search path, the current `MySQL`
//! database). The tables are test tables created with plain SQL, not Forge tables.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
use std::sync::OnceLock;

use aster_forge_db::DatabaseConfig;
use aster_forge_db::schema::verify;
use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError, TableSpec,
    Utf8Gap, Verified,
};
use aster_forge_test::{
    mysql::{MysqlTestContainer, MysqlTestDatabase},
    postgres::PostgresTestContainer,
    suite::TestContainerSuite,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm::{ConnectionTrait as _, DatabaseBackend, DatabaseConnection, Statement};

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

/// Needs a larger statement than any server accepts.
#[derive(Debug)]
struct Wide;

impl ForgeStore for Wide {
    const DOMAIN: ReverseDns = ReverseDns::new("com.example.wide");
    const MIN_ALLOWED_PACKET: u64 = 1 << 40;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        Tokens::tables()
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
    (DatabaseConfig {
        url: url.into(),
        pool_size: 4,
        retry_count: 0,
    })
    .opener()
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
    match verify(
        db,
        tables,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    {
        Err(SchemaCheckError::SchemaOutdated(outdated)) => outdated.gaps().to_vec(),
        other => panic!("schema gaps expected: {other:?}"),
    }
}

async fn preflight_gaps(db: &DatabaseConnection) -> Vec<SchemaGap> {
    match SchemaPreflight::new(
        db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
    let ready = SchemaPreflight::new(
        db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<Tokens>()
    .require::<Cooldowns>()
    .run()
    .await
    .expect("no gap left");
    Tokens::connect(&ready, ()).expect("tokens");
    Cooldowns::connect(&ready, ()).expect("cooldowns");
}

/// `ForgeReady::missing_tables` asks the database, whatever the proof verified (#530): a table
/// outside the verified set is not missing, nor is a view of that name; a name with nothing
/// behind it is, in the order asked. Both tables exist here.
async fn assert_missing_tables_reads_the_database(db: &DatabaseConnection) {
    let ready = verify(
        db,
        Tokens::tables(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the tokens table");
    execute(
        db,
        "CREATE VIEW forge_store_viewed AS SELECT id FROM forge_store_tokens",
    )
    .await;
    assert_eq!(
        ready
            .missing_tables(&[
                "forge_store_absent",
                COOLDOWNS,
                "forge_store_viewed",
                TOKENS,
                "forge_store_gone",
            ])
            .await
            .expect("the catalog"),
        ["forge_store_absent", "forge_store_gone"]
    );
    execute(db, "DROP VIEW forge_store_viewed").await;
    assert_eq!(
        ready
            .missing_tables(&["forge_store_viewed"])
            .await
            .expect("the catalog"),
        ["forge_store_viewed"]
    );

    // Other objects follow each catalog: on `PostgreSQL` an index is a relation, so present; on
    // `MySQL` `information_schema.tables` lists no `TEMPORARY` table, so it is missing whichever
    // pool connection created it.
    match db.get_database_backend() {
        DatabaseBackend::Postgres => {
            execute(
                db,
                "CREATE INDEX forge_store_indexed ON forge_store_tokens (id)",
            )
            .await;
            assert_eq!(
                ready
                    .missing_tables(&["forge_store_indexed"])
                    .await
                    .expect("the catalog"),
                Vec::<&str>::new(),
                "an index is present on PostgreSQL"
            );
            execute(db, "DROP INDEX forge_store_indexed").await;
        }
        DatabaseBackend::MySql => {
            execute(
                db,
                "CREATE TEMPORARY TABLE forge_store_temporary (id BIGINT)",
            )
            .await;
            assert_eq!(
                ready
                    .missing_tables(&["forge_store_temporary"])
                    .await
                    .expect("the catalog"),
                ["forge_store_temporary"],
                "a TEMPORARY table is missing on MySQL"
            );
        }
        _ => {}
    }
}

/// The check of every required table is one query (#449).
async fn assert_the_check_is_one_query(url: &str) {
    use aster_forge_db::DbQueryKind;
    use aster_forge_db::testing::statement_log::{LoggedStatement, StatementLog};

    let log = std::sync::Arc::new(StatementLog::default());
    let handles = (DatabaseConfig {
        url: url.into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .metrics(log.clone())
    .open()
    .await
    .expect("recorded connection");
    log.clear();
    SchemaPreflight::new(
        handles.writer(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<Tokens>()
    .require::<Cooldowns>()
    .run()
    .await
    .expect("both tables are complete");
    assert_eq!(
        log.take(),
        [LoggedStatement::Succeeded(DbQueryKind::Select)]
    );
    handles.close().await.expect("close");
}

/// A view whose own table is gone is a gap, not a failed check.
async fn assert_a_broken_view_is_not_the_table_mysql(db: &DatabaseConnection) {
    execute(db, "CREATE TABLE view_backing (id BIGINT PRIMARY KEY)").await;
    execute(db, "DROP TABLE forge_store_tokens").await;
    execute(
        db,
        "CREATE VIEW forge_store_tokens AS SELECT id FROM view_backing",
    )
    .await;
    execute(db, "DROP TABLE view_backing").await;
    assert_eq!(
        verify_gaps(db, Tokens::tables()).await,
        [SchemaGap::NotATable(TOKENS)]
    );
    execute(db, "DROP VIEW forge_store_tokens").await;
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
    verify(
        db,
        Tokens::tables(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the table again");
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
    verify(
        db,
        Cooldowns::tables(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
    verify(
        &off_path_first,
        Tokens::tables(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("found through the search path");
    SchemaPreflight::new(
        &off_path_first,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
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
            "CREATE TABLE `{}`.forge_store_tokens (id BIGINT PRIMARY KEY, \
             purpose VARCHAR(64) NOT NULL, holder VARCHAR(64))",
            other.name()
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
    verify(
        db,
        Tokens::tables(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the current database's table is complete");
    other.cleanup().await;
}

/// The check result for `Tokens` alone, expected to be that the database is not UTF-8.
async fn not_utf8(db: &DatabaseConnection) -> Vec<Utf8Gap> {
    match verify(
        db,
        Tokens::tables(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    {
        Err(SchemaCheckError::NotUtf8(not_utf8)) => {
            let shown = not_utf8.to_string();
            assert!(shown.contains("cannot store all of UTF-8"), "{shown}");
            not_utf8.gaps().to_vec()
        }
        other => panic!("not UTF-8 expected: {other:?}"),
    }
}

/// A complete table with columns whose character set is not `utf8mb4` refuses the check, naming
/// each. The statements the error prints convert those columns, keep a byte-exact one byte-exact
/// and leave the others alone; then the check passes (#457).
async fn assert_a_latin1_column_is_refused_mysql(db: &DatabaseConnection) {
    execute(
        db,
        "CREATE TABLE forge_store_tokens (id BIGINT PRIMARY KEY, \
         purpose VARCHAR(64) CHARACTER SET latin1 COLLATE latin1_bin, \
         holder VARCHAR(64) CHARACTER SET latin1 NOT NULL DEFAULT 'it''s', \
         other VARCHAR(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL)",
    )
    .await;
    let gaps = not_utf8(db).await;
    assert_eq!(gaps.len(), 2, "{gaps:?}");
    for (gap, name) in gaps.iter().zip(["purpose", "holder"]) {
        let Utf8Gap::Column {
            table: TOKENS,
            column,
            charset,
            fix,
        } = gap
        else {
            panic!("a column expected: {gap:?}");
        };
        assert_eq!((*column, charset.as_str()), (name, "latin1"));
        assert!(gap.to_string().contains(fix), "{gap}");
        execute(db, fix).await;
    }
    let columns = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT CONVERT(CONCAT_WS(' ', column_name, column_type, is_nullable, \
             IFNULL(column_default, '-'), RIGHT(collation_name, 4)) USING utf8mb4) \
             FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = 'forge_store_tokens' \
             AND column_name <> 'id' ORDER BY column_name",
        ))
        .await
        .expect("columns")
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("text"))
        .collect::<Vec<_>>();
    assert_eq!(
        columns,
        [
            "holder varchar(64) NO it's i_ci",
            "other varchar(64) NO - _bin",
            "purpose varchar(64) YES - _bin",
        ]
    );
    let ready = verify(
        db,
        Tokens::tables(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("utf8mb4 again");
    // The check read the server's packet limit: only the store that needs more is refused.
    Tokens::connect(&ready, ()).expect("no minimum");
    let refused = Wide::connect(&ready, ()).expect_err("a minimum above the server's limit");
    let packet = refused.packet_too_small().expect("the limit is the reason");
    assert!(packet.max_allowed_packet >= 1024, "{packet:?}");
    assert_eq!(packet.minimum, Wide::MIN_ALLOWED_PACKET);
}

/// A URL that asks for another character set refuses the check on the same complete table: the
/// server would refuse or alter four-byte characters (#457).
async fn assert_a_utf8mb3_session_is_refused_mysql(url: &str) {
    let separator = if url.contains('?') { '&' } else { '?' };
    let db = pool(&format!("{url}{separator}charset=utf8mb3")).await;
    assert_eq!(
        not_utf8(&db).await,
        [Utf8Gap::Session {
            charset: "utf8mb3".to_owned(),
        }]
    );
    db.close().await.expect("close");
}

/// A `LATIN1` database refuses the check, naming its encoding (#457).
async fn assert_a_latin1_database_is_refused_postgres(container: &PostgresTestContainer) {
    let name = format!("forge_latin1_{}", uuid::Uuid::new_v4().simple());
    let admin = sea_orm::Database::connect(container.admin_url())
        .await
        .expect("admin");
    execute(
        &admin,
        &format!(
            "CREATE DATABASE {name} ENCODING 'LATIN1' TEMPLATE template0 \
             LC_COLLATE 'C' LC_CTYPE 'C'"
        ),
    )
    .await;
    let url = format!(
        "{}/{name}",
        container
            .admin_url()
            .rsplit_once('/')
            .expect("a database path")
            .0
    );
    let db = pool(&url).await;
    execute(
        &db,
        "CREATE TABLE forge_store_tokens (id BIGINT PRIMARY KEY, purpose VARCHAR(64) NOT NULL, \
         holder VARCHAR(64))",
    )
    .await;
    assert_eq!(
        not_utf8(&db).await,
        [Utf8Gap::Database {
            encoding: "LATIN1".to_owned(),
        }]
    );
    db.close().await.expect("close");
    execute(&admin, &format!("DROP DATABASE {name}")).await;
    admin.close().await.expect("close admin");
}

/// A database of its own on the shared container, registered until its `cleanup`.
async fn create_mysql_database(container: &MysqlTestContainer) -> MysqlTestDatabase {
    container
        .create_database(&format!("forge_store_{}", uuid::Uuid::new_v4().simple()))
        .await
}

#[tokio::test]
async fn postgres_forge_store_schema_check() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_store").await;
    let db = pool(database.url()).await;

    assert_gaps_then_a_complete_schema(&db).await;
    assert_missing_tables_reads_the_database(&db).await;
    assert_the_check_is_one_query(database.url()).await;
    assert_a_same_named_view_is_not_the_table(&db).await;
    assert_a_partitioned_table_is_a_table_postgres(&db).await;
    assert_the_check_follows_the_search_path(&db, database.url()).await;
    assert_a_latin1_database_is_refused_postgres(&container).await;

    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_forge_store_schema_check() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let database = create_mysql_database(&container).await;
    let db = pool(database.url()).await;

    assert_gaps_then_a_complete_schema(&db).await;
    assert_missing_tables_reads_the_database(&db).await;
    assert_the_check_is_one_query(database.url()).await;
    assert_a_same_named_view_is_not_the_table(&db).await;
    assert_the_check_reads_the_current_database_mysql(&container, &db).await;
    assert_a_broken_view_is_not_the_table_mysql(&db).await;
    assert_a_latin1_column_is_refused_mysql(&db).await;
    assert_a_utf8mb3_session_is_refused_mysql(database.url()).await;

    db.close().await.expect("close");
    database.cleanup().await;
}
