//! Forge's own tables on `PostgreSQL` resolve in `current_schema()`, the schema `CREATE TABLE`
//! targets, never in another schema further along `search_path` (#376). The case reported: role
//! `other` owns `public.aster_forge_migrations` and grants nothing; role `own` owns schema `own`
//! and keeps the default `search_path` (`"$user", public`). `run_product_migrations` as `own`
//! creates and uses `own.aster_forge_migrations`; it used to find `other`'s table and fail with
//! "permission denied". `testing::capture_schema` looks in the same schema. A single-schema
//! database migrates into `public` as before. Needs `database-container-tests`.

#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::TableSpec;
use aster_forge_db_migration::testing::capture_schema;
use aster_forge_db_migration::{
    CreateForgeTable, FORGE_MIGRATION_TABLE, ForgeHistory, ForgeMigrationSet, ForgeMigrations,
    ForgeTableName, MigrationLockOptions, inspect_forge_history, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
};

/// The suite whose shared container these tests' databases live on.
const SUITE: &str = "aster-forge-db-migration-forge";

const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.pgschema");
const TABLE: &str = "aster_forge_schema_probe";
const ENTRY: &str = "com.astercosm.forge.test.pgschema/m20270101_000001_schema_probe";
/// The entry `other` recorded in its own history.
const OTHER_ENTRY: &str = "com.example.other/m20270101_000001_other";
const OWN_PASSWORD: &str = "own-role-password";
/// sea-orm-migration's history of the (empty) product Migrator.
const PRODUCT_HISTORY: &str = "seaql_migrations";

mod probe {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_schema_probe")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn create(_backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(ColumnDef::new(Alias::new("name")).string_len(64).not_null())
        .to_owned()
}

const CREATE: CreateForgeTable = CreateForgeTable::new(
    "m20270101_000001_schema_probe",
    ForgeTableName::new(TABLE),
    create,
    &[],
);

fn forge() -> ForgeMigrations {
    ForgeMigrations::new().extend(
        ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<probe::Entity>()]).entry(CREATE),
    )
}

struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

async fn migrate(db: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        db,
        forge(),
        &MigrationLockOptions::new("pg-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("Forge migrations");
}

/// Runs `sql`, which may hold several statements, outside the prepared-statement protocol.
async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_unprepared_sql(sql, None)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

async fn strings(db: &DatabaseConnection, sql: &str, values: Vec<&str>) -> Vec<String> {
    db.query_all_raw(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        values.into_iter().map(Into::into),
    ))
    .await
    .unwrap_or_else(|error| panic!("{sql}: {error}"))
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("a text column"))
    .collect()
}

/// The tables of `schema`, sorted.
async fn tables_in(db: &DatabaseConnection, schema: &str) -> Vec<String> {
    strings(
        db,
        "SELECT tablename::text FROM pg_tables WHERE schemaname = $1 ORDER BY 1",
        vec![schema],
    )
    .await
}

/// The entries recorded in `schema`'s history, sorted.
async fn history_in(db: &DatabaseConnection, schema: &str) -> Vec<String> {
    strings(
        db,
        &format!("SELECT version FROM \"{schema}\".{FORGE_MIGRATION_TABLE} ORDER BY 1"),
        Vec::new(),
    )
    .await
}

/// A fresh database on the suite's container, with the superuser connection that set it up.
struct Fixture {
    database: TestDatabase,
    admin_url: String,
    superuser: DatabaseConnection,
    roles: Vec<String>,
}

impl Fixture {
    async fn new() -> Self {
        let suite = TestContainerSuite::new(SUITE);
        let database = TestDatabase::postgres(&suite, "forge_schema").await;
        let TestDatabase::Postgres { container, .. } = &database else {
            unreachable!("a PostgreSQL database")
        };
        let admin_url = container.admin_url().to_owned();
        let superuser = database.connect().await;
        Self {
            database,
            admin_url,
            superuser,
            roles: Vec::new(),
        }
    }

    /// The database's unique name, which the roles are named after (roles are cluster-wide, and
    /// `pg_` names are reserved for them).
    fn name(&self) -> &str {
        self.database
            .url()
            .rsplit_once('/')
            .map(|(_, name)| name)
            .expect("a database URL")
    }

    /// The reported setup: role `other` owns `public.aster_forge_migrations` (with an entry of
    /// its own) and `public.aster_forge_schema_probe`, granting nothing; role `own` owns schema
    /// `own` and keeps the default `search_path`. Returns `own`'s role and schema name.
    async fn other_owns_public_tables(&mut self) -> String {
        let other = format!("{}_other", self.name());
        let own = format!("{}_own", self.name());
        execute(&self.superuser, &format!("CREATE ROLE \"{other}\" NOLOGIN")).await;
        self.roles.push(other.clone());
        execute(
            &self.superuser,
            &format!("CREATE ROLE \"{own}\" LOGIN PASSWORD '{OWN_PASSWORD}'"),
        )
        .await;
        self.roles.push(own.clone());
        execute(
            &self.superuser,
            &format!("CREATE SCHEMA \"{own}\" AUTHORIZATION \"{own}\""),
        )
        .await;
        execute(
            &self.superuser,
            &format!(
                "CREATE TABLE public.{FORGE_MIGRATION_TABLE} \
                 (version varchar PRIMARY KEY, applied_at bigint NOT NULL); \
                 INSERT INTO public.{FORGE_MIGRATION_TABLE} VALUES ('{OTHER_ENTRY}', 0); \
                 ALTER TABLE public.{FORGE_MIGRATION_TABLE} OWNER TO \"{other}\"; \
                 CREATE TABLE public.{TABLE} (other_column text); \
                 ALTER TABLE public.{TABLE} OWNER TO \"{other}\""
            ),
        )
        .await;
        own
    }

    /// A pool on the database as `role`.
    async fn connect_as(&self, role: &str) -> DatabaseConnection {
        let url = self.database.url();
        let (scheme, rest) = url.split_once("://").expect("a URL scheme");
        let (_, host) = rest.split_once('@').expect("URL credentials");
        Database::connect(format!("{scheme}://{role}:{OWN_PASSWORD}@{host}"))
            .await
            .unwrap_or_else(|error| panic!("connect as {role}: {error}"))
    }

    async fn cleanup(self) {
        self.superuser.close().await.expect("close");
        self.database.cleanup().await;
        if self.roles.is_empty() {
            return;
        }
        let admin = Database::connect(&self.admin_url)
            .await
            .expect("admin connection");
        for role in self.roles.iter().rev() {
            execute(&admin, &format!("DROP ROLE IF EXISTS \"{role}\"")).await;
        }
        admin.close().await.expect("close");
    }
}

/// The reported case: `own` creates and uses its own history, twice, and `other`'s tables stay
/// untouched.
#[tokio::test]
async fn postgres_a_role_schema_gets_its_own_history() {
    let mut fixture = Fixture::new().await;
    let own = fixture.other_owns_public_tables().await;
    let db = fixture.connect_as(&own).await;

    migrate(&db).await;
    assert_eq!(
        tables_in(&fixture.superuser, &own).await,
        [FORGE_MIGRATION_TABLE, TABLE, PRODUCT_HISTORY],
        "the histories and the table are created in own's schema"
    );
    assert_eq!(history_in(&fixture.superuser, &own).await, [ENTRY]);
    assert_eq!(
        inspect_forge_history(&db, &forge())
            .await
            .expect("own's history"),
        ForgeHistory::Current {
            pending: Vec::new()
        }
    );
    let probe = capture_schema(&db, TABLE).await;
    assert!(
        probe
            .lines()
            .iter()
            .any(|line| line.starts_with("column name "))
            && !probe
                .lines()
                .iter()
                .any(|line| line.contains("other_column")),
        "own's table is captured:\n{probe}"
    );

    // The second run reads its own history and records nothing.
    migrate(&db).await;
    assert_eq!(history_in(&fixture.superuser, &own).await, [ENTRY]);
    assert_eq!(
        history_in(&fixture.superuser, "public").await,
        [OTHER_ENTRY],
        "other's history is untouched"
    );
    assert_eq!(
        tables_in(&fixture.superuser, "public").await,
        [FORGE_MIGRATION_TABLE, TABLE]
    );

    db.close().await.expect("close");
    fixture.cleanup().await;
}

/// Before `own` migrates, the probe table exists only in `public`: `capture_schema` reports it
/// missing from `own`'s schema instead of describing `other`'s table, and the history is empty.
#[tokio::test]
async fn postgres_a_table_further_along_the_search_path_is_not_captured() {
    let mut fixture = Fixture::new().await;
    let own = fixture.other_owns_public_tables().await;
    let db = fixture.connect_as(&own).await;

    assert_eq!(
        inspect_forge_history(&db, &forge())
            .await
            .expect("no history in own's schema"),
        ForgeHistory::Empty
    );
    let pool = db.clone();
    let capture = tokio::spawn(async move { capture_schema(&pool, TABLE).await }).await;
    let panic = capture
        .expect_err("other's table must not be captured")
        .into_panic();
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap_or_default();
    assert!(
        message.contains("does not exist"),
        "capture panicked with {message:?}"
    );

    db.close().await.expect("close");
    fixture.cleanup().await;
}

/// A single-schema database: the history and the table land in `public`, and a rerun reads it.
#[tokio::test]
async fn postgres_a_single_schema_database_migrates_into_public() {
    let fixture = Fixture::new().await;
    let db = &fixture.superuser;

    migrate(db).await;
    assert_eq!(
        tables_in(db, "public").await,
        [FORGE_MIGRATION_TABLE, TABLE, PRODUCT_HISTORY]
    );
    assert_eq!(history_in(db, "public").await, [ENTRY]);
    migrate(db).await;
    assert_eq!(history_in(db, "public").await, [ENTRY]);
    assert_eq!(
        inspect_forge_history(db, &forge()).await.expect("history"),
        ForgeHistory::Current {
            pending: Vec::new()
        }
    );

    fixture.cleanup().await;
}
