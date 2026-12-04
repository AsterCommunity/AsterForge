//! The reference port's fixture product: an empty database per run (a file-backed `SQLite`
//! database, or one database on the shared `PostgreSQL` and `MySQL` test containers with
//! `database-container-tests`), migrated by the product startup (`run_product_migrations` with
//! the fixture product's migrator), and the `AccountPortFixture` over it.

pub mod database;
pub mod entity;
pub mod migration;
pub mod reference;

use aster_forge_auth::AccountId;
use aster_forge_auth::test_support::account_port::{AccountPortFixture, RawAccountValue};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_validation::username::UsernamePolicy;
use sea_orm::DatabaseConnection;

use database::{Backend, TestDatabase};
use entity::Column;
use migration::FixtureProduct;
use reference::ReferencePort;

/// The reference port over a migrated fixture database.
pub struct ReferenceFixture {
    pub database: TestDatabase,
    pub port: ReferencePort,
}

impl ReferenceFixture {
    pub async fn new(backend: Backend) -> Self {
        let database = TestDatabase::new(backend).await;
        run_product_migrations::<FixtureProduct>(
            &database.db,
            ForgeMigrations::new(),
            &MigrationLockOptions::new("aster-forge-auth-account-port-test"),
        )
        .await
        .expect("the fixture product migrates");
        Self {
            database,
            port: ReferencePort {
                usernames: UsernamePolicy::ASCII_4_TO_16,
            },
        }
    }
}

impl AccountPortFixture for ReferenceFixture {
    type Port = ReferencePort;

    fn port(&self) -> &ReferencePort {
        &self.port
    }

    fn db(&self) -> &DatabaseConnection {
        &self.database.db
    }

    fn usernames(&self) -> &UsernamePolicy {
        &self.port.usernames
    }

    async fn connect(&self) -> DatabaseConnection {
        self.database.connect().await
    }

    async fn write_raw(&self, account: AccountId, value: RawAccountValue<'_>) {
        let (column, value) = match value {
            RawAccountValue::Username(text) => (Column::Username, text.into()),
            RawAccountValue::Email(text) => (Column::Email, text.into()),
            RawAccountValue::PendingEmail(text) => (Column::PendingEmail, text.into()),
            RawAccountValue::PublicId(uuid) => {
                (Column::PublicId, uuid.hyphenated().to_string().into())
            }
            RawAccountValue::SessionVersion(version) => (Column::SessionVersion, version.into()),
            other => panic!("the reference fixture writes every raw value, not {other:?}"),
        };
        reference::write_raw(&self.database.db, account, column, value).await;
    }
}
