//! A product's startup awaits `run_product_migrations` from several async layers (`main`, the CLI's
//! dispatch, the startup phases). The compiler limits how deep such a future may nest (128), and
//! the run itself used to take most of that on Rust 1.95.0 (#486). This file compiles only while
//! the run leaves room for [`startup`]'s layers; it is built with every database backend.

use std::sync::Arc;

use aster_forge_db::clock::Clock;
use aster_forge_db_migration::{
    ForgeMigrations, ForgeMigrationsError, MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::time::SystemClock;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseConnection;

struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// One async layer of a product's startup.
async fn layer<F: Future>(inner: F) -> F::Output {
    inner.await
}

/// Six layers.
async fn phase<F: Future>(inner: F) -> F::Output {
    layer(layer(layer(layer(layer(inner))))).await
}

/// 24 layers around the run: AsterDrive has about ten, so this keeps some room.
async fn startup(db: &DatabaseConnection) -> Result<(), ForgeMigrationsError> {
    phase(phase(phase(phase(async {
        run_product_migrations::<NoProduct>(
            db,
            ForgeMigrations::new(),
            &MigrationLockOptions::new("aster-forge-startup-depth"),
            Clock::new(Arc::new(SystemClock)),
        )
        .await
        .map(drop)
    }))))
    .await
}

#[tokio::test]
async fn a_deep_startup_future_compiles_and_is_send() {
    let database = TestDatabase::sqlite("startup-depth");
    let db = database.connect().await;
    let spawned = db.clone();
    tokio::spawn(async move { startup(&spawned).await })
        .await
        .expect("join")
        .expect("migrated");
    db.close().await.expect("close");
    database.cleanup().await;
}
