use sea_orm::{Database, DatabaseConnection};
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

/// Whether a database named `name` exists, asked through the admin connection at `admin_url`.
///
/// Existence is read from the catalog, not inferred from connectability: a database that
/// refuses connections still exists. Any connection, query, or timeout failure is an error,
/// never "absent".
///
/// # Errors
///
/// Returns the failure when the catalog cannot be queried within ten seconds.
pub(crate) async fn database_exists(admin_url: &str, name: &str) -> Result<bool, String> {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let budget = Duration::from_secs(10);
    let mut options = sea_orm::ConnectOptions::new(admin_url);
    options
        .max_connections(1)
        .connect_timeout(budget)
        .sqlx_logging(false);
    let name = name.to_owned();
    tokio::time::timeout(budget, async move {
        let admin = Database::connect(options)
            .await
            .map_err(|error| error.to_string())?;
        let statement = match admin.get_database_backend() {
            DbBackend::Postgres => Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT 1 FROM pg_database WHERE datname = $1",
                [name.into()],
            ),
            DbBackend::MySql => Statement::from_sql_and_values(
                DbBackend::MySql,
                "SELECT 1 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
                [name.into()],
            ),
            other => return Err(format!("unsupported backend {other:?}")),
        };
        let found = admin
            .query_one_raw(statement)
            .await
            .map_err(|error| error.to_string())?
            .is_some();
        admin.close().await.map_err(|error| error.to_string())?;
        Ok(found)
    })
    .await
    .map_err(|_| format!("timed out after {}s", budget.as_secs()))?
}

/// Whether `CREATE DATABASE` failed because the name already exists.
///
/// `PostgreSQL` reports SQLSTATE `42P04`, or `23505` on `pg_database_datname_index` when a
/// concurrent create of the same name wins between the name check and the catalog insert.
/// `MySQL` reports error number 1007; its message is localized and its SQLSTATE (`HY000`) is
/// generic, so only the number is used.
pub(crate) fn is_duplicate_database(error: &sea_orm::DbErr) -> bool {
    use sea_orm::{DbErr, RuntimeErr};
    let (DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))) =
        error
    else {
        return false;
    };
    error.as_database_error().is_some_and(|database| {
        let code = database.code();
        code.as_deref() == Some("42P04")
            || (code.as_deref() == Some("23505")
                && database.constraint() == Some("pg_database_datname_index"))
            || database
                .try_downcast_ref::<sea_orm::sqlx::mysql::MySqlDatabaseError>()
                .is_some_and(|mysql| mysql.number() == 1007)
    })
}

/// Whether `PostgreSQL` refused to copy a template database because another session (for
/// example a concurrent fixture probe) is connected to it: SQLSTATE `55006`.
#[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
pub(crate) fn is_template_in_use(error: &sea_orm::DbErr) -> bool {
    use sea_orm::{DbErr, RuntimeErr};
    let (DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))) =
        error
    else {
        return false;
    };
    error
        .as_database_error()
        .is_some_and(|database| database.code().as_deref() == Some("55006"))
}

/// Catalog OID of the `PostgreSQL` database `name`, or `None` when it does not exist.
///
/// The OID identifies one database instance: a database dropped and re-created under the same
/// name gets a new OID.
///
/// # Errors
///
/// Returns the failure when the catalog cannot be queried within ten seconds.
#[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
pub(crate) async fn postgres_database_oid(
    admin_url: &str,
    name: &str,
) -> Result<Option<u32>, String> {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let budget = Duration::from_secs(10);
    let mut options = sea_orm::ConnectOptions::new(admin_url);
    options
        .max_connections(1)
        .connect_timeout(budget)
        .sqlx_logging(false);
    let name = name.to_owned();
    tokio::time::timeout(budget, async move {
        let admin = Database::connect(options)
            .await
            .map_err(|error| error.to_string())?;
        let row = admin
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT oid::bigint FROM pg_database WHERE datname = $1",
                [name.into()],
            ))
            .await
            .map_err(|error| error.to_string())?;
        admin.close().await.map_err(|error| error.to_string())?;
        row.map(|row| {
            let oid: i64 = row.try_get_by_index(0).map_err(|error| error.to_string())?;
            u32::try_from(oid).map_err(|error| error.to_string())
        })
        .transpose()
    })
    .await
    .map_err(|_| format!("timed out after {}s", budget.as_secs()))?
}

/// Probe once under a total budget, including connection, query and pool shutdown.
/// Dropping a timed-out probe also drops its owned connection/pool; no cleanup await can hold
/// the fixture lock beyond that same deadline.
pub(crate) async fn fixture_is_usable(url: &str) -> bool {
    use sea_orm::ConnectionTrait;
    let budget = Duration::from_secs(5);
    let mut options = sea_orm::ConnectOptions::new(url);
    options
        .max_connections(1)
        .connect_timeout(budget)
        .sqlx_logging(false);
    bounded_probe(
        budget,
        Box::pin(async move {
            match Database::connect(options).await {
                Ok(connection) => {
                    let usable = connection.execute_unprepared("SELECT 1").await.is_ok();
                    connection.close().await.is_ok() && usable
                }
                Err(_) => false,
            }
        }),
    )
    .await
}

async fn bounded_probe(budget: Duration, probe: impl std::future::Future<Output = bool>) -> bool {
    tokio::time::timeout(budget, probe).await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ConnectionGuard<'a>(&'a AtomicBool);
    impl Drop for ConnectionGuard<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn probe_timeout_cancels_connect_query_and_close_without_retaining_resources() {
        for stalled_stage in 0..3 {
            let released = AtomicBool::new(false);
            let probe = async {
                let _connection = ConnectionGuard(&released);
                for stage in 0..3 {
                    if stage == stalled_stage {
                        std::future::pending::<()>().await;
                    }
                }
                true
            };
            assert!(!bounded_probe(Duration::from_millis(10), probe).await);
            assert!(released.load(Ordering::SeqCst));
        }
        assert!(bounded_probe(Duration::from_secs(1), async { true }).await);
        assert!(!bounded_probe(Duration::from_secs(1), async { false }).await);
    }
}
