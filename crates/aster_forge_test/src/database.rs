use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};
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

/// One-shot readiness probe: connect, `SELECT 1`, close. `Err` says which step failed.
pub(crate) async fn select_one(url: &str) -> Result<(), String> {
    let mut options = ConnectOptions::new(url);
    options
        .max_connections(1)
        .connect_timeout(Duration::from_secs(3))
        .sqlx_logging(false);
    let connection = Database::connect(options)
        .await
        .map_err(|error| format!("connect: {error}"))?;
    let selected = connection
        .execute_unprepared("SELECT 1")
        .await
        .map(|_| ())
        .map_err(|error| format!("SELECT 1: {error}"));
    let closed = connection
        .close()
        .await
        .map_err(|error| format!("close: {error}"));
    selected.and(closed)
}
