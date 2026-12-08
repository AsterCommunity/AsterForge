//! A product's startup awaits `run_product_migrations` from several async layers (`main`, the CLI's
//! dispatch, the startup phases). The compiler limits how deep such a future may nest (128), and
//! the run itself used to take most of that on Rust 1.95.0 (#486). This file compiles only while
//! the run leaves room for `startup`'s layers; it is built with every database backend.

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

/// `$inner` awaited from one nested async block per `.`. Blocks, not functions that take the inner
/// future: such a function stores its argument twice, so nesting them doubles the size each time.
macro_rules! nested {
    ($inner:expr;) => { $inner };
    ($inner:expr; . $($rest:tt)*) => {
        async {
            std::hint::black_box(());
            nested!($inner; $($rest)*).await
        }
    };
}

/// 16 layers around the run. `AsterDrive` has about ten, so this keeps some room.
async fn startup(db: &DatabaseConnection) -> Result<(), ForgeMigrationsError> {
    nested!(
        run_product_migrations::<NoProduct>(
            db,
            ForgeMigrations::new(),
            &MigrationLockOptions::new("aster-forge-startup-depth"),
            Clock::new(Arc::new(SystemClock)),
        );
        . . . . . . . . . . . . . . . .
    )
    .await
    .map(drop)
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
