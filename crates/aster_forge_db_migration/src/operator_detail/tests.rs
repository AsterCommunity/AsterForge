use aster_forge_db::schema::SchemaCheckError;
use aster_forge_db::{DbError, DriverError, DriverStage};
use sea_orm_migration::sea_orm::DbErr;

use crate::{ForgeMigrationsError, MigrationLockError};

const CAUSE: &str = "syntax error at or near \"secret_column\"";

fn driver() -> DriverError {
    DriverError::new(DriverStage::Operation, DbErr::Custom(CAUSE.to_owned()))
}

/// The detail carries the driver's own message; the error's `Display` and `Debug` don't.
fn assert_detail(error: &ForgeMigrationsError, expected: &str) {
    assert_eq!(error.operator_detail().to_string(), expected);
    assert!(!error.to_string().contains("secret_column"), "{error}");
    assert!(!format!("{error:?}").contains("secret_column"), "{error:?}");
}

#[test]
fn a_failed_product_migration_shows_its_own_message() {
    assert_detail(
        &ForgeMigrationsError::ProductMigrations(driver()),
        "running the product migrations failed: database operation failed (custom error): \
         Custom Error: syntax error at or near \"secret_column\"",
    );
}

/// The lock's callback error and a catalog failure behind a transparent `DbError::Driver` are
/// both found, each printed once.
#[test]
fn nested_driver_errors_are_printed_once() {
    assert_detail(
        &ForgeMigrationsError::Lock(MigrationLockError::Migration(driver())),
        "the migration lock or its transaction failed: the migration failed: database operation \
         failed (custom error): Custom Error: syntax error at or near \"secret_column\"",
    );
    assert_detail(
        &ForgeMigrationsError::Schema(SchemaCheckError::Catalog(DbError::Driver(driver()))),
        "verifying the Forge schema failed: the Forge schema check could not read the database \
         catalog: database operation failed (custom error): Custom Error: syntax error at or near \
         \"secret_column\"",
    );
    let lock = MigrationLockError::Database(driver());
    assert_eq!(
        lock.operator_detail().to_string(),
        "the migration lock session failed: database operation failed (custom error): Custom \
         Error: syntax error at or near \"secret_column\""
    );
    assert!(!format!("{lock} {lock:?}").contains("secret_column"));

    let rolled_back = MigrationLockError::CommitRolledBack(DbError::Driver(driver()));
    assert_eq!(
        rolled_back.operator_detail().to_string(),
        "committing the migration transaction failed; it did not commit: database operation \
         failed (custom error): Custom Error: syntax error at or near \"secret_column\""
    );
    assert!(!format!("{rolled_back} {rolled_back:?}").contains("secret_column"));

    let unknown = MigrationLockError::CommitOutcomeUnknown(DbError::CommitOutcomeUnknown(driver()));
    assert_eq!(
        unknown.operator_detail().to_string(),
        "the migration transaction commit outcome is unknown: it may have committed; restart \
         and check the migration history: the database commit outcome is unknown: database \
         operation failed (custom error): Custom Error: syntax error at or near \
         \"secret_column\""
    );
    assert!(!format!("{unknown} {unknown:?}").contains("secret_column"));
}

/// An error without a driver failure renders its plain chain.
#[test]
fn an_error_without_a_driver_failure_is_its_chain() {
    let error = ForgeMigrationsError::Lock(MigrationLockError::Timeout);
    assert_eq!(
        error.operator_detail().to_string(),
        "the migration lock or its transaction failed: another instance held the migration lock \
         for the whole wait"
    );
}
