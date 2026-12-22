//! Real driver errors carry values, SQL and connection details in their text; a `DbError` prints
//! none of it (#305, #261). `SQLite` is covered by the crate's unit tests.

#![expect(clippy::string_slice, reason = "test code: a panic fails the test")]

use aster_forge_db::ExecuteSql as _;
use std::sync::OnceLock;

use aster_forge_db::{
    DatabaseConfig, DatabaseErrorKind, DbError, DbOpenError, DriverCode, DriverStage, SqlState,
};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use sea_orm::Database;
use url::Url;

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-driver-error"))
}

/// Everything the error prints: its `Debug` and the `Display` of every error in its chain.
fn rendered(error: &(dyn std::error::Error + 'static)) -> String {
    let mut shown = format!("{error:?}");
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = next {
        shown.push('\n');
        shown.push_str(&error.to_string());
        next = error.source();
    }
    shown
}

/// `error` is a driver error whose raw text contains every one of `secrets` (so the test proves
/// something) and whose rendering contains none.
fn assert_hidden(error: &DbError, secrets: &[&str]) -> aster_forge_db::DriverError {
    let DbError::Driver(driver) = error else {
        panic!("expected a driver error, got {error:?}");
    };
    let raw = driver.driver().to_string();
    let shown = rendered(error);
    for secret in secrets {
        assert!(
            raw.contains(secret),
            "the driver text lacks {secret:?}: {raw}"
        );
        assert!(!shown.contains(secret), "{shown}");
    }
    driver.clone()
}

/// A wrong password: the driver's text names the user, and the URL carries the password. The
/// error is the connect stage with the server's code, and prints neither.
async fn assert_rejected_login(url: &str, user: &str, password: &str, code: DriverCode) {
    let mut url = Url::parse(url).expect("container URL");
    url.set_username(user).expect("user");
    url.set_password(Some(password)).expect("password");
    let mut config = DatabaseConfig {
        url: String::from(url).into(),
        pool_size: aster_forge_db::DatabaseConfigInput::default().pool_size,
        retry_count: aster_forge_db::DEFAULT_RETRY_COUNT,
    };
    config.retry_count = 0;
    let error = config
        .opener()
        .open()
        .await
        .expect_err("the login is refused");
    let DbOpenError::Connect(driver) = &error else {
        panic!("expected a connection error, got {error:?}");
    };
    assert_eq!(driver.stage(), DriverStage::Connect);
    assert_eq!(driver.code(), Some(code), "{error}");
    let shown = rendered(&error);
    for secret in [user, password] {
        assert!(!shown.contains(secret), "{shown}");
    }
    assert!(driver.driver().to_string().contains(user));
}

#[tokio::test]
async fn postgres_driver_text_stays_inside_the_driver_error() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let db = Database::connect(container.admin_url())
        .await
        .expect("PostgreSQL admin connection");

    // A statement the server refuses: its message quotes the SQL.
    let error = DbError::from(
        db.execute_sql("SELECT 1 secret_fragment_9f2 secret_fragment_9f2")
            .await
            .expect_err("a syntax error"),
    );
    let driver = assert_hidden(&error, &["secret_fragment_9f2"]);
    assert_eq!(
        driver.code(),
        Some(DriverCode::SqlState(SqlState::parse("42601").unwrap()))
    );
    assert_eq!(
        error.to_string(),
        "database operation failed (database error, sqlstate 42601)"
    );

    // A unique violation: the message names the constraint, which is named after the value's
    // column.
    let table = format!("driver_error_users_{}", uuid::Uuid::new_v4().simple());
    // Two statements: only the unprepared protocol carries them.
    db.execute_unprepared_sql(
        &format!(
            "CREATE TABLE {table} (secret_email_c4 TEXT UNIQUE); \
             INSERT INTO {table} VALUES ('alice@example.com')"
        ),
        None,
    )
    .await
    .expect("table");
    let error = DbError::from(
        db.execute_sql(&format!("INSERT INTO {table} VALUES ('alice@example.com')"))
            .await
            .expect_err("a duplicate"),
    );
    let driver = assert_hidden(&error, &["secret_email_c4"]);
    assert_eq!(driver.kind(), Some(DatabaseErrorKind::UniqueConstraint));
    assert_eq!(
        error.to_string(),
        "database operation failed (database error, sqlstate 23505, unique constraint)"
    );

    db.execute_sql(&format!("DROP TABLE {table}"))
        .await
        .expect("drop table");

    // Registered, so a panic leaves the role to a later run's `start`.
    let user = container
        .create_user(
            &format!("forge_secret_user_{}", uuid::Uuid::new_v4().simple()),
            "right",
        )
        .await;
    assert_rejected_login(
        container.admin_url(),
        user.name(),
        "wrong-secret-password-7c",
        DriverCode::SqlState(SqlState::parse("28P01").unwrap()),
    )
    .await;
    user.cleanup().await;
    db.close().await.expect("close");
}

#[tokio::test]
async fn mysql_driver_text_stays_inside_the_driver_error() {
    let container = MysqlTestContainer::start(test_suite()).await;
    // The database and the user below are registered, so a panic leaves them to the next run's
    // `start`.
    let test_database = container
        .create_database(&format!(
            "forge_driver_error_{}",
            uuid::Uuid::new_v4().simple()
        ))
        .await;
    let schema = test_database.name().to_owned();
    let db = Database::connect(container.root_url())
        .await
        .expect("MySQL root connection");

    // A unique violation: `MySQL` quotes the rejected value in its message.
    db.execute_sql(&format!(
        "CREATE TABLE {schema}.users (email VARCHAR(64) UNIQUE)"
    ))
    .await
    .expect("table");
    let insert = format!("INSERT INTO {schema}.users VALUES ('secret-value@example.com')");
    db.execute_sql(&insert).await.expect("first insert");
    let error = DbError::from(db.execute_sql(&insert).await.expect_err("a duplicate"));
    let driver = assert_hidden(&error, &["secret-value@example.com"]);
    assert_eq!(driver.code(), Some(DriverCode::MySql(1062)));
    assert_eq!(driver.kind(), Some(DatabaseErrorKind::UniqueConstraint));
    assert_eq!(
        error.to_string(),
        "database operation failed (database error, mysql error 1062, unique constraint)"
    );

    // A statement the server refuses: its message quotes the SQL.
    let error = DbError::from(
        db.execute_sql("SELECT FROM WHERE secret_fragment_9f2")
            .await
            .expect_err("a syntax error"),
    );
    let driver = assert_hidden(&error, &["secret_fragment_9f2"]);
    assert_eq!(driver.code(), Some(DriverCode::MySql(1064)));

    let user = container
        .create_user(
            &format!(
                "forge_secret_{}",
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            ),
            "right",
        )
        .await;
    let mut url = Url::parse(container.root_url()).expect("URL");
    url.set_path(&format!("/{schema}"));
    assert_rejected_login(
        url.as_str(),
        user.name(),
        "wrong-secret-password-7c",
        DriverCode::MySql(1045),
    )
    .await;
    user.cleanup().await;
    db.close().await.expect("close");
    test_database.cleanup().await;
}
