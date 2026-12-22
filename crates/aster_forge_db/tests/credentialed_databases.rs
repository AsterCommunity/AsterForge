//! Real-driver coverage for raw database credentials containing URL-reserved characters.

#![expect(clippy::string_slice, reason = "test code: a panic fails the test")]

use aster_forge_db::ExecuteSql as _;
use std::sync::OnceLock;

use aster_forge_db::DatabaseConfig;
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use aster_forge_utils::url::CredentialedUrl;
use url::Url;

/// Opens the writer only, as these tests need a bare connection.
async fn connect(
    config: &DatabaseConfig,
) -> Result<sea_orm::DatabaseConnection, aster_forge_db::DbOpenError> {
    config
        .opener()
        .open()
        .await
        .map(|handles| handles.writer().clone())
}

const RAW_PASSWORD: &str = "db#[]{}^+=*@:/?%Special";

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-credentials"))
}

fn base_url_without_userinfo(full_url: &str) -> String {
    let mut url = Url::parse(full_url).expect("test container URL should parse");
    url.set_password(None)
        .expect("test container URL should support a password");
    url.set_username("")
        .expect("test container URL should support a username");
    url.into()
}

fn base_url_for_database_without_userinfo(full_url: &str, database: &str) -> String {
    let mut url = Url::parse(&base_url_without_userinfo(full_url))
        .expect("credential-free test container URL should parse");
    url.set_path(&format!("/{database}"));
    url.into()
}

#[tokio::test]
async fn postgres_connects_with_raw_reserved_password() {
    let container = PostgresTestContainer::start(test_suite()).await;
    // Registered, so a panic leaves the role to a later run's `start`.
    let user = container
        .create_user(
            &format!("forge_{}", uuid::Uuid::new_v4().simple()),
            RAW_PASSWORD,
        )
        .await;
    let username = user.name().to_owned();

    let config = DatabaseConfig {
        url: CredentialedUrl::Credentials {
            base_url: base_url_without_userinfo(container.admin_url()),
            username: Some(username.clone()),
            password: Some(RAW_PASSWORD.to_string()),
        },
        pool_size: aster_forge_db::DatabaseConfigInput::default().pool_size,
        retry_count: 0,
    };
    let database = connect(&config)
        .await
        .expect("PostgreSQL should accept the raw reserved password");
    database
        .execute_sql("SELECT 1")
        .await
        .expect("credentialed PostgreSQL connection should execute a query");
    database
        .close()
        .await
        .expect("PostgreSQL pool should close");

    let wrong_password = "wrong#postgres-secret";
    let wrong_config = DatabaseConfig {
        url: CredentialedUrl::Credentials {
            base_url: base_url_without_userinfo(container.admin_url()),
            username: Some(username.clone()),
            password: Some(wrong_password.to_string()),
        },
        pool_size: aster_forge_db::DatabaseConfigInput::default().pool_size,
        retry_count: 0,
    };
    let error = connect(&wrong_config)
        .await
        .expect_err("wrong PostgreSQL password should reject the connection");
    let message = error.to_string();
    assert!(!message.contains(wrong_password));
    assert!(!message.contains("wrong%23postgres-secret"));

    user.cleanup().await;
}

#[tokio::test]
async fn mysql_connects_with_raw_reserved_password() {
    let container = MysqlTestContainer::start(test_suite()).await;
    // The database and the user (with its grant) are registered, so a panic leaves them to the
    // next run's `start`.
    let test_database = container
        .create_database(&format!("forge_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let database_name = test_database.name().to_owned();
    let user = container
        .create_user(
            &format!("forge_{}", &uuid::Uuid::new_v4().simple().to_string()[..20]),
            RAW_PASSWORD,
        )
        .await;
    user.grant_all_on(&test_database).await;
    let username = user.name().to_owned();

    let config = DatabaseConfig {
        url: CredentialedUrl::Credentials {
            base_url: base_url_for_database_without_userinfo(container.root_url(), &database_name),
            username: Some(username.clone()),
            password: Some(RAW_PASSWORD.to_string()),
        },
        pool_size: aster_forge_db::DatabaseConfigInput::default().pool_size,
        retry_count: 0,
    };
    let database = connect(&config)
        .await
        .expect("MySQL should accept the raw reserved password");
    database
        .execute_sql("SELECT 1")
        .await
        .expect("credentialed MySQL connection should execute a query");
    database.close().await.expect("MySQL pool should close");

    let wrong_password = "wrong#mysql-secret";
    let wrong_config = DatabaseConfig {
        url: CredentialedUrl::Credentials {
            base_url: base_url_for_database_without_userinfo(container.root_url(), &database_name),
            username: Some(username.clone()),
            password: Some(wrong_password.to_string()),
        },
        pool_size: aster_forge_db::DatabaseConfigInput::default().pool_size,
        retry_count: 0,
    };
    let error = connect(&wrong_config)
        .await
        .expect_err("wrong MySQL password should reject the connection");
    let message = error.to_string();
    assert!(!message.contains(wrong_password));
    assert!(!message.contains("wrong%23mysql-secret"));

    test_database.cleanup().await;
    user.cleanup().await;
}
