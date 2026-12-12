//! `assert_schema_equals_entities` on a product's database (#403): the product declares its own
//! tables with entities and passes the Forge domain sets it migrates with, whose entities it
//! cannot name. The Forge tables must have exactly the shape Forge's migrations give them, and a
//! Forge table nobody declared is still refused. `PostgreSQL` and `MySQL` need
//! `database-container-tests`.

#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use aster_forge_db::schema::TableSpec;

use aster_forge_db_migration::testing::{EntityTable, assert_schema_equals_entities};
use aster_forge_db_migration::{
    CreateForgeTable, ForgeIndex, ForgeMigrationSet, ForgeMigrations, ForgeTableName,
    MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
#[cfg(feature = "database-container-tests")]
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{DatabaseBackend, DatabaseConnection};

/// The suite whose shared containers these tests' databases live on.
#[cfg(feature = "database-container-tests")]
const SUITE: &str = "aster-forge-db-migration-product-schema";

const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.test.productschema");
const FORGE_TABLE: &str = "aster_forge_product_probe";
const FORGE_INDEX: &str = "idx_aster_forge_product_probe_name";

/// The Forge domain's table, as its crate declares it. A product cannot name this entity: here it
/// only builds the domain's `TableSpec`, as a domain crate's store does.
mod forge_probe {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_product_probe")]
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

/// The product's own table.
mod product {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "products")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(column_type = "String(StringLen::N(32))")]
        pub title: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn create_forge_table(backend: DatabaseBackend) -> TableCreateStatement {
    let _ = backend;
    Table::create()
        .table(Alias::new(FORGE_TABLE))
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

const CREATE_FORGE_TABLE: CreateForgeTable = CreateForgeTable::new(
    "m20270201_000001_product_probe",
    ForgeTableName::new(FORGE_TABLE),
    create_forge_table,
    &[ForgeIndex::new(FORGE_INDEX, &["name"])],
);

/// The Forge sets the product migrates with: one domain's.
fn forge() -> ForgeMigrations {
    ForgeMigrations::new().extend(
        ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<forge_probe::Entity>()])
            .entry(CREATE_FORGE_TABLE),
    )
}

/// The product's entity tables.
fn product_tables() -> Vec<EntityTable> {
    vec![EntityTable::of::<product::Entity>()]
}

/// What the product's own migrations do, beyond creating `products`.
#[derive(Clone, Copy)]
enum Extra {
    None,
    /// A product migration that changes a Forge table.
    AltersForgeTable,
    /// A product migration that creates a Forge-prefixed table no set declares.
    CreatesForgeTable,
}

struct ProductMigration(Extra);

impl MigrationName for ProductMigration {
    fn name(&self) -> &'static str {
        "m20270201_000001_products"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ProductMigration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("products"))
                    .col(
                        ColumnDef::new(Alias::new("id"))
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(Alias::new("title"))
                            .string_len(32)
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;
        match self.0 {
            Extra::None => Ok(()),
            Extra::AltersForgeTable => {
                manager
                    .alter_table(
                        Table::alter()
                            .table(Alias::new(FORGE_TABLE))
                            .add_column(ColumnDef::new(Alias::new("product_note")).text().null())
                            .to_owned(),
                    )
                    .await
            }
            Extra::CreatesForgeTable => {
                manager
                    .create_table(
                        Table::create()
                            .table(Alias::new("aster_forge_stray"))
                            .col(ColumnDef::new(Alias::new("id")).big_integer().primary_key())
                            .to_owned(),
                    )
                    .await
            }
        }
    }
}

/// The product's migrator; `EXTRA` selects an [`Extra`].
struct Product<const EXTRA: u8>;

const NONE: u8 = 0;
const ALTERS_FORGE_TABLE: u8 = 1;
const CREATES_FORGE_TABLE: u8 = 2;

impl<const EXTRA: u8> MigratorTrait for Product<EXTRA> {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let extra = match EXTRA {
            ALTERS_FORGE_TABLE => Extra::AltersForgeTable,
            CREATES_FORGE_TABLE => Extra::CreatesForgeTable,
            _ => Extra::None,
        };
        vec![Box::new(ProductMigration(extra))]
    }
}

async fn migrate<M: MigratorTrait + 'static>(db: &DatabaseConnection) {
    run_product_migrations::<M>(
        db,
        forge(),
        &MigrationLockOptions::new("product-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the product migrates");
}

/// Whether the check panics for `migrated` against `forge` and `tables`, on a fresh `expected`.
async fn rejects(
    migrated: &DatabaseConnection,
    expected: &DatabaseConnection,
    forge: fn() -> ForgeMigrations,
    tables: fn() -> Vec<EntityTable>,
) -> bool {
    let (migrated, expected) = (migrated.clone(), expected.clone());
    tokio::spawn(async move {
        assert_schema_equals_entities(&migrated, &expected, forge(), tables()).await;
    })
    .await
    .is_err_and(|error| error.is_panic())
}

/// The scenarios on one backend; each needs three databases (`fresh` makes one).
async fn scenarios(fresh: impl AsyncFn() -> (TestDatabase, DatabaseConnection)) {
    async fn close((database, db): (TestDatabase, DatabaseConnection)) {
        db.close().await.expect("close");
        database.cleanup().await;
    }

    // A product migrated with a Forge domain, and a scratch database per check.
    let migrated = fresh().await;
    migrate::<Product<NONE>>(&migrated.1).await;

    // Before #403 a product could only pass its own entity tables, and the domain's table was
    // an undeclared Forge table: the check panicked.
    let expected = fresh().await;
    assert!(
        rejects(
            &migrated.1,
            &expected.1,
            ForgeMigrations::new,
            product_tables
        )
        .await,
        "the domain's table is undeclared without its set"
    );
    close(expected).await;

    // With the sets it migrates with, the product's database passes.
    let expected = fresh().await;
    assert_schema_equals_entities(&migrated.1, &expected.1, forge(), product_tables()).await;
    close(expected).await;

    // A table declared both by an entity and by a set is refused.
    let expected = fresh().await;
    assert!(
        rejects(&migrated.1, &expected.1, forge, || {
            let mut tables = product_tables();
            tables.push(EntityTable::of::<forge_probe::Entity>().index(FORGE_INDEX, &["name"]));
            tables
        })
        .await,
        "declared twice"
    );
    close(expected).await;
    close(migrated).await;

    // A product migration that changes a Forge table makes it differ from Forge's migrations.
    let migrated = fresh().await;
    migrate::<Product<ALTERS_FORGE_TABLE>>(&migrated.1).await;
    let expected = fresh().await;
    assert!(
        rejects(&migrated.1, &expected.1, forge, product_tables).await,
        "a Forge table changed by the product"
    );
    close(expected).await;
    close(migrated).await;

    // A Forge-prefixed table no set declares is still refused.
    let migrated = fresh().await;
    migrate::<Product<CREATES_FORGE_TABLE>>(&migrated.1).await;
    let expected = fresh().await;
    assert!(
        rejects(&migrated.1, &expected.1, forge, product_tables).await,
        "an undeclared Forge table"
    );
    close(expected).await;
    close(migrated).await;
}

#[tokio::test]
async fn sqlite_product_schema() {
    #[expect(
        clippy::large_futures,
        reason = "the scenarios migrate several databases one after another; the test runs once, so the future's size costs nothing"
    )]
    scenarios(async || {
        let database = TestDatabase::sqlite("product-schema");
        let db = database.connect().await;
        (database, db)
    })
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_product_schema() {
    let suite = TestContainerSuite::new(SUITE);
    #[expect(
        clippy::large_futures,
        reason = "the scenarios migrate several databases one after another; the test runs once, so the future's size costs nothing"
    )]
    scenarios(async || {
        let database = TestDatabase::postgres(&suite, "product_schema").await;
        let db = database.connect().await;
        (database, db)
    })
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_product_schema() {
    let suite = TestContainerSuite::new(SUITE);
    #[expect(
        clippy::large_futures,
        reason = "the scenarios migrate several databases one after another; the test runs once, so the future's size costs nothing"
    )]
    scenarios(async || {
        let database = TestDatabase::mysql(&suite, "product_schema").await;
        let db = database.connect().await;
        (database, db)
    })
    .await;
}
