//! `bind_limit::max_bind_parameters` against real backends: a statement binding exactly the limit
//! runs, one more value is refused. `SQLite` always; `PostgreSQL` and `MySQL` with
//! `database-container-tests`.

// The SQLite case needs `sqlite`, the container cases `database-container-tests` (#293).
#![cfg(any(feature = "sqlite", feature = "database-container-tests"))]
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::bind_limit::max_bind_parameters;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, Value};

/// One row counting `1`, filtered by `1 IN (<count> bound values)`.
fn statement(db: &DatabaseConnection, count: usize) -> Statement {
    let backend = db.get_database_backend();
    let placeholders = (1..=count)
        .map(|index| match backend {
            sea_orm::DatabaseBackend::Postgres => format!("${index}"),
            _ => "?".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    Statement::from_sql_and_values(
        backend,
        format!("SELECT COUNT(*) FROM (SELECT 1 AS one) AS one_row WHERE 1 IN ({placeholders})"),
        (0..count).map(|_| Value::from(1_i64)),
    )
}

async fn exactly_the_limit_binds(db: &DatabaseConnection) {
    let limit = max_bind_parameters(db.get_database_backend());
    let row = db
        .query_one_raw(statement(db, limit))
        .await
        .expect("exactly the limit binds")
        .expect("one row");
    assert_eq!(row.try_get_by_index::<i64>(0).expect("value"), 1);
    db.query_one_raw(statement(db, limit + 1))
        .await
        .expect_err("one value past the limit is refused");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_binds_exactly_its_limit() {
    let db = sea_orm::Database::connect("sqlite::memory:")
        .await
        .expect("sqlite");
    exactly_the_limit_binds(&db).await;
    db.close().await.expect("close");
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_test::mysql::MysqlTestContainer;
    use aster_forge_test::postgres::PostgresTestContainer;
    use aster_forge_test::suite::TestContainerSuite;

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("asterforge-db-bind-limit")
    }

    #[tokio::test]
    async fn postgres_binds_exactly_its_limit() {
        let container = PostgresTestContainer::start(&suite()).await;
        let database = container.create_database("bind_limit").await;
        let db = database.connect().await;
        super::exactly_the_limit_binds(&db).await;
        db.close().await.expect("close");
        database.cleanup().await;
    }

    #[tokio::test]
    async fn mysql_binds_exactly_its_limit() {
        let container = MysqlTestContainer::start(&suite()).await;
        let db = sea_orm::Database::connect(container.root_url())
            .await
            .expect("mysql");
        super::exactly_the_limit_binds(&db).await;
        db.close().await.expect("close");
    }
}
