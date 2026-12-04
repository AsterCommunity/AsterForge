//! The account port contract (`test_support::account_port`) against the reference port, a
//! fixture product table created by the product startup (`run_product_migrations`): on `SQLite`
//! always, on `PostgreSQL` and `MySQL` with `database-container-tests`. Products run the same
//! suite against their own port.

mod account_port_support;

use account_port_support::ReferenceFixture;
use account_port_support::database::Backend;
use aster_forge_auth::test_support::account_port::check_account_port;

async fn contract(backend: Backend) {
    let fixture = ReferenceFixture::new(backend).await;
    check_account_port(&fixture).await;
    fixture.database.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_account_port() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_account_port() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_account_port() {
    contract(Backend::MySql).await;
}
