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

/// One-shot readiness probe: connect, `SELECT 1`, close.
pub(crate) async fn select_one(url: &str) -> bool {
    let mut options = ConnectOptions::new(url);
    options
        .max_connections(1)
        .connect_timeout(Duration::from_secs(3))
        .sqlx_logging(false);
    match Database::connect(options).await {
        Ok(connection) => {
            let usable = connection.execute_unprepared("SELECT 1").await.is_ok();
            connection.close().await.is_ok() && usable
        }
        Err(_) => false,
    }
}
