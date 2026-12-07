//! Helpers shared by the `PostgreSQL` and `MySQL` container tests.

use sea_orm::{ConnectionTrait, DbErr, ExecResult, Statement};

/// Runs one statement through the prepared-statement protocol, as
/// `aster_forge_db::ExecuteSql::execute_sql` does. This crate's tests use `SeaORM` directly:
/// `aster_forge_db` dev-depends on this crate, and a dev-dependency back on it would be a cycle
/// that a release of both crates cannot publish.
pub async fn execute<C: ConnectionTrait>(db: &C, sql: &str) -> Result<ExecResult, DbErr> {
    db.execute_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
}
