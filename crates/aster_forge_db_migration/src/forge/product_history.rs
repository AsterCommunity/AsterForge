//! The product's migration history, classified the one way both [`super::run_product_migrations`]
//! (under the lock, before the Forge entries) and [`inspect_product_history`] (read-only, for a
//! CLI preflight or `doctor`) use, so neither reports as current a database the other refuses.

use std::collections::HashSet;

use aster_forge_db::{DriverError, DriverStage};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbErr};

use super::{ForgeMigrationsError, ProductPreflight, UpgradeFloor, floor};
use crate::coordination::MigrationLockOptions;

/// The state of the product's migration history, see [`inspect_product_history`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProductHistory {
    /// No product migration has run and no install marker table exists: a new database.
    Empty {
        /// Every product migration, in run order.
        pending: Vec<String>,
    },
    /// Every recorded version is the product's, at or past the floor, with no gap.
    Current {
        /// The product migrations the history records, in run order.
        applied: Vec<String>,
        /// The product migrations not recorded yet, in run order.
        pending: Vec<String>,
    },
}

impl ProductHistory {
    /// The product migrations the history records, in run order: none for a new database. Tools
    /// and tests read the recorded versions here, never from the history table.
    #[must_use]
    pub fn applied(&self) -> &[String] {
        match self {
            Self::Empty { .. } => &[],
            Self::Current { applied, .. } => applied,
        }
    }

    /// The product migrations a run would apply, in run order.
    #[must_use]
    pub fn pending(&self) -> &[String] {
        match self {
            Self::Empty { pending } | Self::Current { pending, .. } => pending,
        }
    }
}

/// Product versions the history records but the product's migrator does not know.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnknownProductMigrations {
    /// The unknown recorded versions, sorted.
    pub unknown: Vec<String>,
}

/// Product migrations missing before one that ran.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProductHistoryGap {
    /// The missing migrations, in run order.
    pub missing: Vec<String>,
}

/// Install marker tables found over an empty product history.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnanchoredProductHistory {
    /// The marker tables present, in declaration order.
    pub markers: Vec<&'static str>,
}

/// What the product declared about its upgrades in [`MigrationLockOptions`], the floor checked
/// against its migrations.
#[derive(Clone, Copy, Debug)]
pub(super) struct ProductPolicy {
    floor: Option<UpgradeFloor>,
    install_markers: &'static [&'static str],
    /// Called by the run only; [`inspect_product_history`] classifies.
    pub(super) preflight: Option<ProductPreflight>,
}

impl ProductPolicy {
    /// The policy of `options` for the migrator `M`; refuses, before any database access, a
    /// floor that names none of `M`'s migrations.
    pub(super) fn of<M: MigratorTrait>(
        options: &MigrationLockOptions,
    ) -> Result<Self, ForgeMigrationsError> {
        Ok(Self {
            floor: options.upgrade_floor().map(floor::known::<M>).transpose()?,
            install_markers: options.existing_install_markers(),
            preflight: options.preflight(),
        })
    }
}

/// Classifies the product's migration history for the migrator `M` with the upgrade floor and
/// the install markers of `options`, without changing anything: it never creates the history
/// table, so it also works without DDL rights. [`super::run_product_migrations`] runs the same
/// classification under the migration lock before anything else and refuses what this refuses.
///
/// The history is refused, in this order, when:
///
/// 1. it is empty, but tables of an existing installation are present
///    ([`MigrationLockOptions::with_existing_install_markers`]): an installation whose history was
///    lost or never written, or (on `MySQL`, whose DDL commits statement by statement) a first
///    run whose first migration created a marker table and then failed; running the first
///    migration again would fail partway ([`ForgeMigrationsError::UnanchoredProductHistory`]);
/// 2. it is not empty and lacks the upgrade floor migration
///    ([`MigrationLockOptions::with_upgrade_floor`], [`ForgeMigrationsError::BelowUpgradeFloor`]);
/// 3. it records versions the product's migrator does not know: a newer or another build
///    migrated it ([`ForgeMigrationsError::UnknownProductHistory`]). Versions before the floor
///    are no exception: sea-orm's product step refuses any applied version missing from the
///    list too, and this only moves that refusal before the Forge entries;
/// 4. a migration is missing before one that ran: not a history any build of the product wrote
///    ([`ForgeMigrationsError::ProductHistoryGap`]).
///
/// # Errors
///
/// [`ForgeMigrationsError::UnknownUpgradeFloor`] before any database access;
/// [`ForgeMigrationsError::UnanchoredProductHistory`],
/// [`ForgeMigrationsError::BelowUpgradeFloor`], [`ForgeMigrationsError::UnknownProductHistory`]
/// or [`ForgeMigrationsError::ProductHistoryGap`] for a history the run refuses (see the module
/// docs for the order); [`ForgeMigrationsError::ProductHistory`] when the history or the catalog
/// cannot be read.
pub async fn inspect_product_history<M, C>(
    db: &C,
    options: &MigrationLockOptions,
) -> Result<ProductHistory, ForgeMigrationsError>
where
    M: MigratorTrait,
    C: ConnectionTrait,
{
    classify::<M, C>(db, ProductPolicy::of::<M>(options)?).await
}

/// [`inspect_product_history`] with the policy already checked.
pub(super) async fn classify<M, C>(
    db: &C,
    policy: ProductPolicy,
) -> Result<ProductHistory, ForgeMigrationsError>
where
    M: MigratorTrait,
    C: ConnectionTrait,
{
    let migrations: Vec<String> = M::migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    let applied = super::recorded_versions(db, &M::migration_table_name().to_string())
        .await
        .map_err(read_error)?;
    if applied.is_empty() {
        let mut markers = Vec::new();
        for marker in policy.install_markers {
            if super::table_exists(db, marker).await.map_err(read_error)? {
                markers.push(*marker);
            }
        }
        if !markers.is_empty() {
            return Err(ForgeMigrationsError::UnanchoredProductHistory(
                UnanchoredProductHistory { markers },
            ));
        }
        aster_forge_logging::debug!(
            history = "empty",
            pending = migrations.len(),
            "product migration history inspected"
        );
        return Ok(ProductHistory::Empty {
            pending: migrations,
        });
    }
    if let Some(floor) = policy.floor
        && !applied.iter().any(|version| version == floor.migration())
    {
        return Err(ForgeMigrationsError::BelowUpgradeFloor(floor));
    }
    let known: HashSet<&str> = migrations.iter().map(String::as_str).collect();
    let mut unknown: Vec<String> = applied
        .iter()
        .filter(|version| !known.contains(version.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(ForgeMigrationsError::UnknownProductHistory(
            UnknownProductMigrations { unknown },
        ));
    }
    let recorded: HashSet<&str> = applied.iter().map(String::as_str).collect();
    // Every recorded version is known, so the last applied one has a position.
    let last_applied = migrations
        .iter()
        .rposition(|name| recorded.contains(name.as_str()))
        .unwrap_or(0);
    let missing: Vec<String> = migrations
        .iter()
        .take(last_applied)
        .filter(|name| !recorded.contains(name.as_str()))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(ForgeMigrationsError::ProductHistoryGap(ProductHistoryGap {
            missing,
        }));
    }
    // No gap, so every pending migration comes after the last applied one.
    let (applied, pending): (Vec<String>, Vec<String>) = migrations
        .iter()
        .cloned()
        .partition(|name| recorded.contains(name.as_str()));
    aster_forge_logging::debug!(
        history = "current",
        pending = pending.len(),
        "product migration history inspected"
    );
    Ok(ProductHistory::Current { applied, pending })
}

fn read_error(error: DbErr) -> ForgeMigrationsError {
    ForgeMigrationsError::ProductHistory(DriverError::new(DriverStage::Operation, error))
}
