use chrono::TimeZone;
use sea_orm::DatabaseConnection;

use super::*;
use crate::connection::{DatabaseConfig, connect};
use crate::interleave::Scenario;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
}

fn secs(seconds: i64) -> chrono::Duration {
    chrono::Duration::seconds(seconds)
}

async fn bare_db() -> DatabaseConnection {
    connect(&DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .await
    .unwrap()
}

async fn db() -> DatabaseConnection {
    let db = bare_db().await;
    let backend = db.get_database_backend();
    for statement in [
        create_external_auth_login_flows_table(backend),
        create_external_auth_pending_flows_table(backend),
        create_external_auth_identities_table(backend),
    ] {
        db.execute(&statement).await.unwrap();
    }
    for index in [
        create_external_auth_login_flows_expires_at_index(),
        create_external_auth_pending_flows_expires_at_index(),
        create_external_auth_identities_account_index(),
    ] {
        db.execute(&index).await.unwrap();
    }
    db
}

fn login_flow(state: &str, browser: &str) -> LoginFlowRecord {
    LoginFlowRecord {
        state_hash: aster_forge_crypto::sha256_hex(state.as_bytes()),
        browser_binding_hash: aster_forge_crypto::sha256_hex(browser.as_bytes()),
        provider_key: "github".into(),
        nonce: Some("nonce".into()),
        pkce_verifier: Some("verifier".into()),
        redirect_uri: "https://app.example/callback".into(),
        return_path: "/files".into(),
        expires_at: t0() + secs(300),
    }
}

fn pending_flow(token: &str, browser: &str) -> PendingFlowRecord {
    PendingFlowRecord {
        flow_hash: aster_forge_crypto::sha256_hex(token.as_bytes()),
        browser_binding_hash: aster_forge_crypto::sha256_hex(browser.as_bytes()),
        provider_key: "github".into(),
        identity_namespace: "https://github.com".into(),
        subject: "1001".into(),
        email: None,
        link_account: None,
        provider_email: None,
        display_name: Some("Alice".into()),
        preferred_username: Some("alice".into()),
        return_path: "/".into(),
        expires_at: t0() + secs(1800),
    }
}

fn identity(account: &str, subject: &str) -> IdentityRecord {
    IdentityRecord {
        identity_hash: identity_hash("https://github.com", subject),
        account: account.into(),
        provider_key: "github".into(),
        identity_namespace: "https://github.com".into(),
        subject: subject.into(),
        email_snapshot: Some("alice@example.com".into()),
        display_name_snapshot: None,
        created_at: t0(),
        last_login_at: None,
    }
}

#[tokio::test]
async fn missing_tables_are_typed_schema_errors() {
    let db = bare_db().await;
    let store = ExternalAuthFlowStore::new();
    let error = store
        .find_identity(&db, "https://github.com", "1")
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ExternalAuthStoreError::SchemaOutdated {
                migration: FORGE_EXTERNAL_AUTH_LOGIN_FLOWS_MIGRATION,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("forge_migrations()"));
}

#[test]
fn identity_hashes_separate_namespace_and_subject() {
    assert_eq!(identity_hash("a", "b").len(), 64);
    assert_ne!(identity_hash("a\nb", "c"), identity_hash("a", "b\nc"));
    assert_ne!(identity_hash("ab", "c"), identity_hash("a", "bc"));
    assert_ne!(identity_hash("1:a", "b"), identity_hash("1", ":ab"));
    assert_ne!(identity_hash("a", "b"), identity_hash("a", "B"));
}

#[test]
fn key_columns_compare_byte_for_byte_on_mysql() {
    use sea_orm::sea_query::MysqlQueryBuilder;
    let sql =
        create_external_auth_identities_table(DatabaseBackend::MySql).to_string(MysqlQueryBuilder);
    assert!(
        sql.contains("`account` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL"),
        "{sql}"
    );
}

#[test]
fn login_flow_debug_hides_secrets() {
    let debug = format!("{:?}", login_flow("state", "browser"));
    assert!(!debug.contains("verifier") && !debug.contains("nonce\""));
}

#[tokio::test]
async fn login_flows_are_single_use_browser_bound_and_expire() {
    let db = db().await;
    let store = ExternalAuthFlowStore::new();
    let flow = login_flow("state-1", "browser-1");
    store
        .insert_login_flow(&db, flow.clone(), t0())
        .await
        .unwrap();
    let browser = |value: &str| aster_forge_crypto::sha256_hex(value.as_bytes());
    assert_eq!(
        store
            .consume_login_flow(&db, &flow.state_hash, &browser("other"), t0())
            .await
            .unwrap(),
        None,
        "another browser"
    );
    assert_eq!(
        store
            .consume_login_flow(
                &db,
                &flow.state_hash,
                &browser("browser-1"),
                t0() + secs(300)
            )
            .await
            .unwrap(),
        None,
        "expired at the deadline"
    );
    let consumed = store
        .consume_login_flow(
            &db,
            &flow.state_hash,
            &browser("browser-1"),
            t0() + secs(299),
        )
        .await
        .unwrap();
    assert_eq!(consumed, Some(flow.clone()));
    assert_eq!(
        store
            .consume_login_flow(&db, &flow.state_hash, &browser("browser-1"), t0())
            .await
            .unwrap(),
        None,
        "single use"
    );
}

#[tokio::test]
async fn concurrent_callbacks_consume_a_login_flow_once() {
    let db = db().await;
    let store = ExternalAuthFlowStore::new();
    let flow = login_flow("state-1", "browser-1");
    store
        .insert_login_flow(&db, flow.clone(), t0())
        .await
        .unwrap();
    let scenario = Scenario::new();
    let after_read = scenario
        .arm("external_auth.consume_login.after_read")
        .unwrap();
    let first = scenario.spawn("first", {
        let (db, store, flow) = (db.clone(), store.clone(), flow.clone());
        async move {
            store
                .consume_login_flow(&db, &flow.state_hash, &flow.browser_binding_hash, t0())
                .await
                .unwrap()
        }
    });
    let paused = after_read.reached().await.unwrap();
    after_read.pass(1);
    let second = scenario
        .spawn("second", {
            let (db, store, flow) = (db.clone(), store.clone(), flow.clone());
            async move {
                store
                    .consume_login_flow(&db, &flow.state_hash, &flow.browser_binding_hash, t0())
                    .await
                    .unwrap()
            }
        })
        .join()
        .await
        .unwrap();
    paused.release();
    assert!(second.is_some());
    assert!(first.join().await.unwrap().is_none());
}

#[tokio::test]
async fn pending_flows_are_browser_bound_and_consumed_once() {
    let db = db().await;
    let store = ExternalAuthFlowStore::new();
    let flow = pending_flow("token-1", "browser-1");
    store
        .insert_pending_flow(&db, flow.clone(), t0())
        .await
        .unwrap();
    let browser = |value: &str| aster_forge_crypto::sha256_hex(value.as_bytes());
    for lock in [false, true] {
        assert_eq!(
            store
                .find_pending_flow(&db, &flow.flow_hash, &browser("other"), t0(), lock)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .find_pending_flow(&db, &flow.flow_hash, &browser("browser-1"), t0(), lock)
                .await
                .unwrap(),
            Some(flow.clone())
        );
    }
    assert!(
        store
            .set_pending_link(&db, &flow.flow_hash, "7", Some("alice@example.com"), t0())
            .await
            .unwrap()
    );
    let found = store
        .find_pending_flow(&db, &flow.flow_hash, &browser("browser-1"), t0(), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.email.as_deref(), Some("alice@example.com"));
    assert_eq!(found.link_account.as_deref(), Some("7"));
    // A later offer replaces the account and the tied address.
    assert!(
        store
            .set_pending_link(&db, &flow.flow_hash, "8", None, t0())
            .await
            .unwrap()
    );
    assert!(
        store
            .set_pending_link(&db, &flow.flow_hash, "8", None, t0())
            .await
            .unwrap(),
        "offering the same link again still stands"
    );
    assert!(
        !store
            .set_pending_link(&db, &flow.flow_hash, "8", None, t0() + secs(1800))
            .await
            .unwrap(),
        "an expired flow takes no offer"
    );
    let found = store
        .find_pending_flow(&db, &flow.flow_hash, &browser("browser-1"), t0(), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (found.email, found.link_account.as_deref()),
        (None, Some("8"))
    );
    assert!(
        !store
            .consume_pending_flow(&db, &flow.flow_hash, t0() + secs(1800))
            .await
            .unwrap(),
        "expired at the deadline"
    );
    assert!(
        store
            .consume_pending_flow(&db, &flow.flow_hash, t0())
            .await
            .unwrap()
    );
    assert!(
        !store
            .consume_pending_flow(&db, &flow.flow_hash, t0())
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .find_pending_flow(&db, &flow.flow_hash, &browser("browser-1"), t0(), false)
            .await
            .unwrap(),
        None
    );
    assert!(
        !store
            .set_pending_link(&db, &flow.flow_hash, "8", None, t0())
            .await
            .unwrap(),
        "a consumed flow takes no offer"
    );
}

#[tokio::test]
async fn one_identity_links_to_one_account() {
    let db = db().await;
    let store = ExternalAuthFlowStore::new();
    assert_eq!(
        store
            .insert_identity(&db, &identity("1", "1001"))
            .await
            .unwrap(),
        "1"
    );
    assert_eq!(
        store
            .insert_identity(&db, &identity("2", "1001"))
            .await
            .unwrap(),
        "1",
        "the first link stands"
    );
    assert_eq!(
        store
            .insert_identity(&db, &identity("1", "1001"))
            .await
            .unwrap(),
        "1",
        "relinking to the same account is a no-op"
    );
    let found = store
        .find_identity(&db, "https://github.com", "1001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.account, "1");
    assert!(
        !store
            .touch_identity(&db, &found.identity_hash, "2", None, None, t0())
            .await
            .unwrap(),
        "not linked to account 2"
    );
    assert!(
        store
            .touch_identity(
                &db,
                &found.identity_hash,
                "1",
                Some("new@example.com"),
                Some("Alice A"),
                t0() + secs(5),
            )
            .await
            .unwrap()
    );
    let touched = store
        .find_identity(&db, "https://github.com", "1001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(touched.email_snapshot.as_deref(), Some("new@example.com"));
    assert_eq!(touched.last_login_at, Some(t0() + secs(5)));

    assert_eq!(
        store
            .insert_identity(&db, &identity("1", "1002"))
            .await
            .unwrap(),
        "1"
    );
    assert_eq!(
        store
            .insert_identity(&db, &identity("2", "1003"))
            .await
            .unwrap(),
        "2"
    );
    let ones: Vec<_> = store
        .list_identities(&db, "1")
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.subject)
        .collect();
    assert_eq!(ones.len(), 2);
    assert!(
        !store
            .delete_identity(&db, "2", &identity_hash("https://github.com", "1001"))
            .await
            .unwrap(),
        "not account 2's identity"
    );
    assert!(
        store
            .delete_identity(&db, "1", &identity_hash("https://github.com", "1001"))
            .await
            .unwrap()
    );
    assert_eq!(store.delete_account_identities(&db, "1").await.unwrap(), 1);
    assert_eq!(store.list_identities(&db, "2").await.unwrap().len(), 1);
}

#[tokio::test]
async fn cleanup_removes_flows_expired_at_or_before_now() {
    let db = db().await;
    let store = ExternalAuthFlowStore::new();
    store
        .insert_login_flow(&db, login_flow("s", "b"), t0())
        .await
        .unwrap();
    store
        .insert_pending_flow(&db, pending_flow("t", "b"), t0())
        .await
        .unwrap();
    let _ = store
        .insert_identity(&db, &identity("1", "1"))
        .await
        .unwrap();
    assert_eq!(
        store.delete_expired(&db, t0() + secs(299)).await.unwrap(),
        0
    );
    assert_eq!(
        store.delete_expired(&db, t0() + secs(300)).await.unwrap(),
        1
    );
    assert_eq!(
        store.delete_expired(&db, t0() + secs(1800)).await.unwrap(),
        1
    );
    assert_eq!(
        store.list_identities(&db, "1").await.unwrap().len(),
        1,
        "identities are not flows"
    );
}

/// An existing table without a column the store writes is reported with the
/// migration that provides it, before any write.
#[tokio::test]
async fn a_table_missing_a_column_is_a_typed_schema_error() {
    let db = bare_db().await;
    let backend = db.get_database_backend();
    db.execute(&create_external_auth_login_flows_table(backend))
        .await
        .unwrap();
    db.execute(&create_external_auth_identities_table(backend))
        .await
        .unwrap();
    db.execute_unprepared(
        "CREATE TABLE external_auth_pending_flows (flow_hash TEXT PRIMARY KEY, expires_at TEXT)",
    )
    .await
    .unwrap();
    let error = ExternalAuthFlowStore::new()
        .verify_schema(&db)
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ExternalAuthStoreError::SchemaOutdated { missing, migration }
                if missing == "column `external_auth_pending_flows.browser_binding_hash`"
                    && *migration == FORGE_EXTERNAL_AUTH_PENDING_FLOWS_MIGRATION
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn account_keys_must_compare_byte_for_byte() {
    let db = db().await;
    let store = ExternalAuthFlowStore::new();
    for bad in ["", " 1", "1 ", "a\tb"] {
        assert!(matches!(
            store.list_identities(&db, bad).await,
            Err(ExternalAuthStoreError::InvalidAccount)
        ));
        assert!(matches!(
            store.insert_identity(&db, &identity(bad, "1")).await,
            Err(ExternalAuthStoreError::InvalidAccount)
        ));
    }
}

/// The stored key is derived from the namespace and subject, so a stale or
/// forged key cannot store one identity twice.
#[tokio::test]
async fn identity_keys_are_derived_not_trusted() {
    let db = db().await;
    let store = ExternalAuthFlowStore::new();
    let mut forged = identity("2", "1001");
    forged.identity_hash = "0".repeat(64);
    assert_eq!(
        store
            .insert_identity(&db, &identity("1", "1001"))
            .await
            .unwrap(),
        "1"
    );
    assert_eq!(store.insert_identity(&db, &forged).await.unwrap(), "1");
    assert_eq!(store.list_identities(&db, "2").await.unwrap().len(), 0);
}

#[tokio::test]
async fn a_table_without_its_primary_key_is_a_typed_schema_error() {
    let db = bare_db().await;
    let backend = db.get_database_backend();
    db.execute(&create_external_auth_login_flows_table(backend))
        .await
        .unwrap();
    db.execute(&create_external_auth_pending_flows_table(backend))
        .await
        .unwrap();
    db.execute_unprepared(
        "CREATE TABLE external_auth_identities (identity_hash TEXT, account TEXT, \
         provider_key TEXT, identity_namespace TEXT, subject TEXT, email_snapshot TEXT, \
         display_name_snapshot TEXT, created_at TEXT, updated_at TEXT, last_login_at TEXT)",
    )
    .await
    .unwrap();
    let error = ExternalAuthFlowStore::new()
        .verify_schema(&db)
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ExternalAuthStoreError::SchemaOutdated { missing, .. }
                if missing == "primary key `external_auth_identities(identity_hash)`"
        ),
        "{error:?}"
    );
}
