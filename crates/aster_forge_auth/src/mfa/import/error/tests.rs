//! How a TOTP import's error becomes a preflight's and a migration's.

use super::*;

/// A failed statement, the import's own or one that read the legacy users, stays the driver's
/// error in both conversions. A misfit of the legacy users keeps the account import's type, and
/// every other error is a misfit of its own.
#[test]
fn a_failed_statement_stays_one_and_everything_else_is_a_misfit() {
    let lost = || DbErr::Custom("lost".to_owned());
    let failed = || {
        [
            TotpImportError::from(lost()),
            TotpImportError::LegacyUsers(AccountImportError::from(lost())),
        ]
    };
    for error in failed() {
        let converted = PreflightError::from(error);
        assert!(
            matches!(&converted, PreflightError::Database(DbErr::Custom(text)) if text == "lost"),
            "the preflight gets the failed statement: {converted:?}"
        );
    }
    for error in failed() {
        let converted = DbErr::from(error);
        assert!(
            matches!(&converted, DbErr::Custom(text) if text == "lost"),
            "the migration gets the driver's error: {converted:?}"
        );
    }
    let users = PreflightError::from(TotpImportError::LegacyUsers(
        AccountImportError::TableMissing { table: "passkeys" },
    ));
    assert!(
        matches!(&users, PreflightError::Unfit(error) if error.is::<AccountImportError>()),
        "{users:?}"
    );
    let target = PreflightError::from(TotpImportError::TargetMissing { table: "factors" });
    assert!(
        matches!(&target, PreflightError::Unfit(error) if error.is::<TotpImportError>()),
        "{target:?}"
    );
}
