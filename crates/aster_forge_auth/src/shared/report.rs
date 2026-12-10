//! The summary line of an import's refusal report: what the account and MFA imports hand to
//! `aster_forge_db_migration`'s `RefusalReport`.

/// `error`'s `Display`, then each of its causes after `": "`.
pub(crate) fn error_summary(error: &dyn std::error::Error) -> String {
    let mut summary = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        summary.push_str(": ");
        summary.push_str(&error.to_string());
        cause = error.source();
    }
    summary
}
