use aster_forge_db::{DriverError, DriverStage};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::sea_orm::{DbBackend, DbErr};

use super::*;
use crate::forge::{ForeignKeyEnforcement, ForeignKeyViolation, ForgeMigrationsAssemblyError};

fn driver() -> DriverError {
    DriverError::new(
        DriverStage::Operation,
        DbErr::Custom("driver text".to_owned()),
    )
}

const FLOOR: UpgradeFloor = UpgradeFloor::new("m20260101_000001_baseline", "v1.2.0");

/// Every variant the product can match on, with the kind Forge gives it. (`Schema` carries a
/// `SchemaCheckError` built only by `aster_forge_db`; the exhaustive `match` in `kind` covers it.)
#[test]
fn every_variant_has_its_documented_kind() {
    use ForgeMigrationsErrorKind::{Failed, Misconfigured, RefusedData, RefusedHistory};
    let cases = [
        (
            ForgeMigrationsError::UnknownHistory(UnknownForgeMigrations::default()),
            RefusedHistory,
        ),
        (
            ForgeMigrationsError::BelowUpgradeFloor(FLOOR),
            RefusedHistory,
        ),
        (
            ForgeMigrationsError::UnanchoredProductHistory(UnanchoredProductHistory::default()),
            RefusedHistory,
        ),
        (
            ForgeMigrationsError::UnknownProductHistory(UnknownProductMigrations::default()),
            RefusedHistory,
        ),
        (
            ForgeMigrationsError::ProductHistoryGap(ProductHistoryGap::default()),
            RefusedHistory,
        ),
        (
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(
                ReverseDns::new("com.astercosm.test"),
            )),
            Misconfigured,
        ),
        (
            ForgeMigrationsError::UnknownUpgradeFloor(FLOOR),
            Misconfigured,
        ),
        (
            ForgeMigrationsError::SqliteWriterPool {
                max_connections: Some(4),
            },
            Misconfigured,
        ),
        (
            ForgeMigrationsError::PreflightRefused(PreflightRefusal::new()),
            RefusedData,
        ),
        (ForgeMigrationsError::Preflight(driver()), Failed),
        (
            ForgeMigrationsError::PreflightUnfit(Box::new(driver())),
            Misconfigured,
        ),
        (ForgeMigrationsError::History(driver()), Failed),
        (
            ForgeMigrationsError::UnrecordedAfterRun(ForgeMigrationsPending::default()),
            Failed,
        ),
        (
            ForgeMigrationsError::Lock(MigrationLockError::UnsupportedBackend {
                backend: DbBackend::Sqlite,
            }),
            Failed,
        ),
        (ForgeMigrationsError::ForgeEntries(driver()), Failed),
        (ForgeMigrationsError::ProductMigrations(driver()), Failed),
        (ForgeMigrationsError::ProductHistory(driver()), Failed),
        (ForgeMigrationsError::SqliteForeignKeys(driver()), Failed),
        (
            ForgeMigrationsError::SqliteForeignKeyState {
                requested: ForeignKeyEnforcement::On,
            },
            Failed,
        ),
        (
            ForgeMigrationsError::ForeignKeyViolations(ForeignKeyViolations {
                violations: vec![ForeignKeyViolation {
                    table: "child".to_owned(),
                    rowid: Some(1),
                    parent: "parent".to_owned(),
                    foreign_key: 0,
                }],
            }),
            Failed,
        ),
    ];
    for (error, kind) in &cases {
        assert_eq!(error.kind(), *kind, "{error:?}");
    }
}

#[test]
fn kind_names_are_stable() {
    assert_eq!(
        ForgeMigrationsErrorKind::RefusedHistory.as_str(),
        "refused_history"
    );
    assert_eq!(
        ForgeMigrationsErrorKind::Misconfigured.as_str(),
        "misconfigured"
    );
    assert_eq!(
        ForgeMigrationsErrorKind::RefusedData.as_str(),
        "refused_data"
    );
    assert_eq!(ForgeMigrationsErrorKind::Failed.as_str(), "failed");
}

/// The message names the setting the connection kept: the other one than requested.
#[test]
fn a_foreign_key_state_names_both_settings() {
    assert_eq!(
        ForgeMigrationsError::SqliteForeignKeyState {
            requested: ForeignKeyEnforcement::Off,
        }
        .to_string(),
        "the SQLite foreign-key setting stayed on after requesting off"
    );
    assert_eq!(
        ForgeMigrationsError::SqliteForeignKeyState {
            requested: ForeignKeyEnforcement::On,
        }
        .to_string(),
        "the SQLite foreign-key setting stayed off after requesting on"
    );
}
