//! Connection and error helpers shared by the `PostgreSQL` and `MySQL` containers.

use sea_orm::{Database, DatabaseConnection, DbErr};
use std::time::Duration;

pub(crate) async fn connect_with_retry(database_url: &str, service: &str) -> DatabaseConnection {
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    loop {
        match Database::connect(database_url).await {
            Ok(database) => return database,
            Err(error) if tokio::time::Instant::now() >= deadline => {
                panic!("{service} test database did not become ready: {error}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// One readiness attempt: connect, run `SELECT 1`, and close, all bounded by `budget`.
pub(crate) async fn answers(url: &str, budget: Duration) -> bool {
    use sea_orm::ConnectionTrait;
    let mut options = sea_orm::ConnectOptions::new(url);
    options
        .max_connections(1)
        .connect_timeout(budget)
        .sqlx_logging(false);
    tokio::time::timeout(budget, async move {
        match Database::connect(options).await {
            Ok(connection) => {
                let queried = connection.execute_unprepared("SELECT 1").await.is_ok();
                connection.close().await.is_ok() && queried
            }
            Err(_) => false,
        }
    })
    .await
    .unwrap_or(false)
}

/// SQLSTATE and `MySQL` error number of a database error, if `error` is one.
///
/// Errors are classified by these codes only, never by message text, which `MySQL` localizes.
fn database_codes(error: &DbErr) -> Option<(Option<String>, Option<u16>)> {
    use sea_orm::RuntimeErr;
    let (DbErr::Exec(RuntimeErr::SqlxError(error))
    | DbErr::Query(RuntimeErr::SqlxError(error))
    | DbErr::Conn(RuntimeErr::SqlxError(error))) = error
    else {
        return None;
    };
    let database = error.as_database_error()?;
    let number = database
        .try_downcast_ref::<sea_orm::sqlx::mysql::MySqlDatabaseError>()
        .map(sea_orm::sqlx::mysql::MySqlDatabaseError::number);
    Some((database.code().map(std::borrow::Cow::into_owned), number))
}

/// Whether an `INSERT` hit an existing primary key: SQLSTATE `23505`, or `MySQL` error 1062.
pub(crate) fn is_unique_violation(error: &DbErr) -> bool {
    database_codes(error).is_some_and(|(code, number)| {
        number.map_or(code.as_deref() == Some("23505"), |number| number == 1062)
    })
}

/// Whether `CREATE DATABASE` or `CREATE TABLE` lost a race to a concurrent identical create.
///
/// `PostgreSQL` reports `42P04` (database) or `42P07` (table) when the object already exists,
/// and `23505` when a concurrent create wins between its existence check and its catalog
/// insert. `MySQL`'s `IF NOT EXISTS` forms never fail this way; error 1007 covers a plain
/// `CREATE DATABASE` of an existing schema.
pub(crate) fn is_concurrent_create(error: &DbErr) -> bool {
    database_codes(error).is_some_and(|(code, number)| match number {
        Some(number) => number == 1007,
        None => matches!(code.as_deref(), Some("42P04" | "42P07" | "23505")),
    })
}

/// Whether `PostgreSQL` refused to copy a template because another session is connected to
/// it (SQLSTATE `55006`), for example a product's probe of its own template.
pub(crate) fn is_template_in_use(error: &DbErr) -> bool {
    database_codes(error).is_some_and(|(code, _)| code.as_deref() == Some("55006"))
}
