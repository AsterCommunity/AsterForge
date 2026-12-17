//! How an import's error becomes a preflight's.

use super::*;

/// A failed statement is never hidden in [`PreflightError::Unfit`], and a misfit is never reported
/// as one.
#[test]
fn only_a_failed_statement_is_a_database_error_in_the_preflight() {
    let failed = PreflightError::from(AccountImportError::from(DbErr::Custom("lost".to_owned())));
    assert!(
        matches!(&failed, PreflightError::Database(DbErr::Custom(text)) if text == "lost"),
        "expected the failed statement, got {failed:?}"
    );
    let misfit = PreflightError::from(AccountImportError::TableMissing { table: "passkeys" });
    assert!(
        matches!(&misfit, PreflightError::Unfit(error) if error.is::<AccountImportError>()),
        "expected the import's own error, got {misfit:?}"
    );
}
