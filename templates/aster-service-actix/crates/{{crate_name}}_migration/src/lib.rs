//! Database migrations for the generated Aster service.
//!
//! Forge creates its own infrastructure tables (`aster_forge_runtime_leases`,
//! `aster_forge_scheduled_tasks`, `aster_forge_system_config`, `aster_forge_mail_outbox`,
//! `aster_forge_audit_logs`) from the migration sets this service extends explicitly
//! ([`forge_migrations`]), recorded in their own history (`aster_forge_migrations`). The list below
//! holds only this service's migrations, as new modules in this crate; they may use the Forge
//! tables only through Forge's APIs. Start the service through [`run`], which runs the Forge
//! migrations first, then these, under one cross-process lock, and verifies the result (the
//! history under the lock, the tables after the commit and unlock).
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

/// The Forge domains this service uses, one migration set each. Extending a domain twice is an
/// error; dropping one whose entries already ran is refused at startup as unknown history.
pub fn forge_migrations() -> aster_forge_db_migration::ForgeMigrations {
    aster_forge_db_migration::ForgeMigrations::new()
        .extend(aster_forge_runtime::migrations())
        .extend(aster_forge_tasks::migrations())
        .extend(aster_forge_config::system::migrations())
        .extend(aster_forge_mail::migrations())
        .extend(aster_forge_audit::migrations())
}

/// Runs the pending Forge migrations, then this service's, under the cross-process migration
/// lock, and verifies the Forge history under it; after the commit and the lock's release it
/// verifies every Forge table and column. Startup and tests call
/// this instead of `MigratorTrait::up`. The returned `ForgeReady` is what Forge stores are built
/// from; it carries `clock`, the process's one clock, which every store built from it reads.
///
/// # Errors
///
/// Returns the failure of the step that failed (assembly, lock, history, migrations or
/// verification).
pub async fn run(
    db: &sea_orm_migration::sea_orm::DatabaseConnection,
    clock: aster_forge_db::clock::Clock,
) -> Result<aster_forge_db_migration::ForgeReady, aster_forge_db_migration::ForgeMigrationsError> {
    aster_forge_db_migration::run_product_migrations::<Migrator>(
        db,
        forge_migrations(),
        &aster_forge_db_migration::MigrationLockOptions::new(MIGRATION_LOCK_NAMESPACE),
        clock,
    )
    .await
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        // This service's migrations, in order. Forge's tables are not listed here: they come
        // from the sets in `forge_migrations`, which `run` executes first.
        Vec::new()
    }
}
