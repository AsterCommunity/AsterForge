//! Database migrations for the generated Aster service.
//!
//! Forge creates its own infrastructure tables (`aster_forge_runtime_leases`,
//! `aster_forge_scheduled_tasks`, `aster_forge_system_config`, `aster_forge_mail_outbox`,
//! `aster_forge_audit_logs`) with its own migrator and history (`aster_forge_migrations`). The
//! list below holds only this service's migrations, as new modules in this crate; they may use
//! the Forge tables only through Forge's APIs. Start the service through [`run`], which runs the
//! Forge migrations first, then these, under one cross-process lock, and verifies the result.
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

/// Runs the pending Forge migrations, then this service's, under the cross-process migration
/// lock, then verifies that every Forge migration is applied. Startup and tests call this
/// instead of `MigratorTrait::up`.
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
        // This service's migrations, in order. Forge's tables are not listed here: they come
        // from `aster_forge_db_migration::ForgeMigrator`, which `run` executes first.
        Vec::new()
    }
}
