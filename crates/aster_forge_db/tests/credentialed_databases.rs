//! Real-driver coverage for raw database credentials containing URL-reserved characters.

use std::panic::AssertUnwindSafe;

use aster_forge_db::{DatabaseConfig, connect};
use futures::FutureExt;
use sea_orm::{ConnectionTrait, Database};
use url::Url;

const RAW_PASSWORD: &str = "db#[]{}^+=*@:/?%Special";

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
    let container = aster_forge_test::postgres().await;
    let admin = Database::connect(container.admin_url())
        .await
        .expect("PostgreSQL admin connection should open");
    let username = format!("forge_{}", uuid::Uuid::new_v4().simple());
    admin
        .execute_unprepared(&format!("DROP ROLE IF EXISTS {username}"))
        .await
        .expect("stale PostgreSQL test role should be removable");
    admin
        .execute_unprepared(&format!(
            "CREATE ROLE {username} LOGIN PASSWORD '{RAW_PASSWORD}'"
        ))
        .await
        .expect("PostgreSQL test role should be created");

    // The role lives on the shared server: drop it even when an assertion fails.
    let outcome = AssertUnwindSafe(async {
        let mut config = DatabaseConfig::with_credentials(
            base_url_without_userinfo(container.admin_url()),
            Some(username.clone()),
            Some(RAW_PASSWORD.to_string()),
        );
        config.retry_count = 0;
        let database = connect(&config)
            .await
            .expect("PostgreSQL should accept the raw reserved password");
        database
            .execute_unprepared("SELECT 1")
            .await
            .expect("credentialed PostgreSQL connection should execute a query");
        database
            .close()
            .await
            .expect("PostgreSQL pool should close");

        let wrong_password = "wrong#postgres-secret";
        let mut wrong_config = DatabaseConfig::with_credentials(
            base_url_without_userinfo(container.admin_url()),
            Some(username.clone()),
            Some(wrong_password.to_string()),
        );
        wrong_config.retry_count = 0;
        let error = connect(&wrong_config)
            .await
            .expect_err("wrong PostgreSQL password should reject the connection");
        let message = error.to_string();
        assert!(!message.contains(wrong_password));
        assert!(!message.contains("wrong%23postgres-secret"));
    })
    .catch_unwind()
    .await;
    admin
        .execute_unprepared(&format!("DROP ROLE {username}"))
        .await
        .expect("PostgreSQL test role should be removed");
    admin
        .close()
        .await
        .expect("PostgreSQL admin pool should close");
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn mysql_connects_with_raw_reserved_password() {
    let container = aster_forge_test::mysql().await;
    let admin = Database::connect(container.root_url())
        .await
        .expect("MySQL admin connection should open");
    let username = format!("forge_{}", &uuid::Uuid::new_v4().simple().to_string()[..20]);
    let test_database = container.database().await;
    let database_name = test_database.name().to_owned();
    admin
        .execute_unprepared(&format!("DROP USER IF EXISTS '{username}'@'%'"))
        .await
        .expect("stale MySQL test user should be removable");
    admin
        .execute_unprepared(&format!(
            "CREATE USER '{username}'@'%' IDENTIFIED BY '{RAW_PASSWORD}'"
        ))
        .await
        .expect("MySQL test user should be created");
    admin
        .execute_unprepared(&format!(
            "GRANT ALL PRIVILEGES ON {database_name}.* TO '{username}'@'%'"
        ))
        .await
        .expect("MySQL test user should receive product database access");

    // The user lives on the shared server: drop it even when an assertion fails.
    let outcome = AssertUnwindSafe(async {
        let mut config = DatabaseConfig::with_credentials(
            base_url_for_database_without_userinfo(container.root_url(), &database_name),
            Some(username.clone()),
            Some(RAW_PASSWORD.to_string()),
        );
        config.retry_count = 0;
        let database = connect(&config)
            .await
            .expect("MySQL should accept the raw reserved password");
        database
            .execute_unprepared("SELECT 1")
            .await
            .expect("credentialed MySQL connection should execute a query");
        database.close().await.expect("MySQL pool should close");

        let wrong_password = "wrong#mysql-secret";
        let mut wrong_config = DatabaseConfig::with_credentials(
            base_url_for_database_without_userinfo(container.root_url(), &database_name),
            Some(username.clone()),
            Some(wrong_password.to_string()),
        );
        wrong_config.retry_count = 0;
        let error = connect(&wrong_config)
            .await
            .expect_err("wrong MySQL password should reject the connection");
        let message = error.to_string();
        assert!(!message.contains(wrong_password));
        assert!(!message.contains("wrong%23mysql-secret"));
    })
    .catch_unwind()
    .await;
    admin
        .execute_unprepared(&format!("DROP USER '{username}'@'%'"))
        .await
        .expect("MySQL test user should be removed");
    admin.close().await.expect("MySQL admin pool should close");
    test_database.cleanup().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}
