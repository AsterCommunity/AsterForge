//! The product's upgrade floor: the oldest release a database may come from.
//!
//! A product that squashes or drops old migrations (and the data-upgrade code and tests that
//! went with them) supports upgrading only from a release that has applied a given migration.
//! It declares that once, with [`MigrationLockOptions::with_upgrade_floor`], and
//! [`super::run_product_migrations`] refuses a database whose product history lacks the floor
//! migration before any migration runs. A database without product history (a new one) is
//! unaffected.

use aster_forge_db::{DriverError, DriverStage};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

use super::ForgeMigrationsError;
#[cfg(doc)]
use crate::coordination::MigrationLockOptions;

/// The oldest release a product upgrades from, named by the last product migration that release
/// applied.
///
/// ```
/// use aster_forge_db_migration::{MigrationLockOptions, UpgradeFloor};
///
/// let options = MigrationLockOptions::new("example:database_migrations")
///     .with_upgrade_floor(UpgradeFloor::new("m20260101_000001_baseline", "v1.2.0"));
/// assert_eq!(options.upgrade_floor().map(UpgradeFloor::release), Some("v1.2.0"));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpgradeFloor {
    migration: &'static str,
    release: &'static str,
}

impl UpgradeFloor {
    /// `migration` is one of the product's migrations (`MigratorTrait::migrations`), the last
    /// one `release` applied; `release` is what the refusal tells the operator to upgrade to
    /// first, such as `v0.7.3`.
    #[must_use]
    pub const fn new(migration: &'static str, release: &'static str) -> Self {
        Self { migration, release }
    }

    /// The floor migration.
    #[must_use]
    pub const fn migration(self) -> &'static str {
        self.migration
    }

    /// The release the operator upgrades to first.
    #[must_use]
    pub const fn release(self) -> &'static str {
        self.release
    }
}

/// `floor` when it names one of `M`'s migrations; checked before any database access.
pub(super) fn known<M: MigratorTrait>(
    floor: UpgradeFloor,
) -> Result<UpgradeFloor, ForgeMigrationsError> {
    if M::migrations()
        .iter()
        .any(|migration| migration.name() == floor.migration)
    {
        Ok(floor)
    } else {
        Err(ForgeMigrationsError::UnknownUpgradeFloor(floor))
    }
}

/// Refuses a database whose product history is not empty and lacks the floor migration.
pub(super) async fn check<M, C>(db: &C, floor: UpgradeFloor) -> Result<(), ForgeMigrationsError>
where
    M: MigratorTrait,
    C: ConnectionTrait,
{
    let recorded = super::recorded_versions(db, &M::migration_table_name().to_string())
        .await
        .map_err(|error| {
            ForgeMigrationsError::ProductHistory(DriverError::new(DriverStage::Operation, error))
        })?;
    if recorded.is_empty() || recorded.iter().any(|version| version == floor.migration) {
        aster_forge_logging::debug!(
            floor = floor.release,
            history = recorded.len(),
            "product upgrade floor checked"
        );
        Ok(())
    } else {
        Err(ForgeMigrationsError::BelowUpgradeFloor(floor))
    }
}
