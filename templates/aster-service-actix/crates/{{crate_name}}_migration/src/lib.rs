//! Database migrations for the generated Aster service.
//!
//! Forge ships the migrations of its own infrastructure tables (runtime leases, scheduled tasks,
//! system config, mail outbox, audit logs) through `aster_forge_db_migration::forge_migrations()`,
//! registered once as the last line of the list below. Product-specific migrations go before it,
//! as new modules in this crate, and never depend on a Forge-owned table. Start the service
//! through [`run`], which migrates under the cross-process lock and verifies the Forge entries.
#![deny(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

pub use sea_orm_migration::prelude::*;

/// Service migrator.
pub struct Migrator;

/// Migration lock namespace of this service. It is a persistent deployment contract: keep it
/// stable across releases so instances of different versions serialize on the same lock.
pub const MIGRATION_LOCK_NAMESPACE: &str = "{{crate_name}}:database_migrations";

/// Runs every pending migration under the cross-process migration lock, then verifies that every
/// Forge migration is registered and applied. Startup and tests call this instead of
/// `MigratorTrait::up`.
///
/// # Errors
///
/// Returns the lock, migration or verification failure.
pub async fn run(
    db: &sea_orm_migration::sea_orm::DatabaseConnection,
) -> Result<(), aster_forge_db_migration::ForgeMigrationsError> {
    aster_forge_db_migration::run_product_migrations::<Migrator>(
        db,
        &aster_forge_db_migration::MigrationLockOptions::new(MIGRATION_LOCK_NAMESPACE),
    )
    .await
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        // Product migrations go here, before the Forge list.
        let mut migrations: Vec<Box<dyn MigrationTrait>> = Vec::new();
        // Forge's own infrastructure-table migrations: always the last line. Forge
        // upgrades append to this list.
        migrations.extend(aster_forge_db_migration::forge_migrations());
        migrations
    }
}
