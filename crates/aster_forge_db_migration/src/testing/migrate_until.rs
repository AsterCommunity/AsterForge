//! Migrating part of the way, for a product's upgrade tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aster_forge_db::clock::Clock;
use aster_forge_db::schema::ForgeReady;
use sea_orm_migration::MigratorTrait;
use sea_orm_migration::sea_orm::DatabaseConnection;

use crate::forge::product_steps::{ProductMigrationStop, ProductSteps};
use crate::{ForgeMigrations, ForgeMigrationsError, MigrationLockOptions};

/// Why [`run_product_migrations_until`] stopped.
#[derive(Debug, thiserror::Error)]
pub enum MigrateUntilError {
    /// The product's Migrator has no migration of that name. Nothing touched the database.
    #[error("the product has no migration named {name}")]
    UnknownProductMigration {
        /// The name the stop gave.
        name: &'static str,
    },
    /// The named product migration already ran: the database is past the stop. The Forge entries
    /// ran; no product migration did.
    #[error("the product migration {name} has already run")]
    AlreadyApplied {
        /// The name the stop gave.
        name: &'static str,
    },
    /// The run failed as [`crate::run_product_migrations`] fails.
    #[error(transparent)]
    Migrations(#[from] ForgeMigrationsError),
}

/// [`crate::run_product_migrations`], stopping the product's own migrations at `stop` (feature
/// `test-support`): for an upgrade test that migrates to the release before a data migration,
/// writes rows in the old shape, then finishes with `run_product_migrations` and asserts the
/// result.
///
/// It is the production run, not a second path: the same cross-process lock, the product's
/// preflight ([`MigrationLockOptions::with_preflight`]), the Forge entries before the product's
/// migrations (all of them), the history check under the lock and the schema check after it. The
/// preflight gets only the product migrations up to the stop, and is not called when there are
/// none, so a check runs only when the stop lets the migration it guards run. Only the product
/// step stops early, at the pending migrations before `stop`'s migration
/// ([`ProductMigrationStop::Before`]) or through it ([`ProductMigrationStop::Through`]). The stop
/// names a migration, so a migration added later never shifts it the way a step count would.
///
/// There is no rollback: a product's own `down` tests are outside the stepper.
///
/// # Errors
///
/// [`MigrateUntilError::UnknownProductMigration`] before any database access,
/// [`MigrateUntilError::AlreadyApplied`] when the named migration is not pending, and
/// [`MigrateUntilError::Migrations`] as `run_product_migrations` fails.
pub async fn run_product_migrations_until<M>(
    db: &DatabaseConnection,
    forge: ForgeMigrations,
    options: &MigrationLockOptions,
    stop: ProductMigrationStop,
    clock: Clock,
) -> Result<ForgeReady, MigrateUntilError>
where
    M: MigratorTrait + 'static,
{
    let name = stop.name();
    if !M::migrations()
        .iter()
        .any(|migration| migration.name() == name)
    {
        return Err(MigrateUntilError::UnknownProductMigration { name });
    }
    let not_pending = Arc::new(AtomicBool::new(false));
    let ready = crate::forge::migrate::<M>(
        db,
        forge,
        options,
        ProductSteps::Until {
            stop,
            not_pending: Arc::clone(&not_pending),
        },
        clock,
    )
    .await?;
    if not_pending.load(Ordering::Relaxed) {
        return Err(MigrateUntilError::AlreadyApplied { name });
    }
    Ok(ready)
}
