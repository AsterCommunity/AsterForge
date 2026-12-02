use crate::transaction::with_transaction;
use chrono::TimeZone;
use sea_orm::DatabaseConnection;

use super::*;
use crate::connection::{DatabaseConfig, connect};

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
    use crate::schema::{
        external_auth_identities as identities, external_auth_login_flows as login_flows,
        external_auth_pending_flows as pending_flows,
    };
    let db = bare_db().await;
    crate::schema::create_test_table(
        &db,
        login::Entity,
        &[(
            login_flows::EXPIRES_AT_INDEX,
            &[login_flows::EXPIRES_AT],
            false,
        )],
    )
    .await;
    crate::schema::create_test_table(
        &db,
        pending::Entity,
        &[(
            pending_flows::EXPIRES_AT_INDEX,
            &[pending_flows::EXPIRES_AT],
            false,
        )],
    )
    .await;
    crate::schema::create_test_table(
        &db,
        identity::Entity,
        &[(identities::ACCOUNT_INDEX, &[identities::ACCOUNT], false)],
    )
    .await;
    db
}

fn account(key: &str) -> AccountKey {
    AccountKey::new(key).unwrap()
}

fn login_flow(state: &str, browser: &str) -> LoginFlowRecord {
    LoginFlowRecord {
        state: StateHash::of(state),
        browser: BrowserBinding::of(browser),
        provider_key: "github".into(),
        nonce: Some("nonce".into()),
        pkce_verifier: Some("verifier".into()),
        redirect_uri: "https://app.example/callback".into(),
        return_path: "/files".into(),
        expires_at: t0() + secs(300),
    }
}

fn pending_flow(token: &str, browser: &str) -> PendingFlow {
    PendingFlow {
        flow: FlowHash::of(token),
        browser: BrowserBinding::of(browser),
        provider_key: "github".into(),
        identity_namespace: "https://github.com".into(),
        subject: "1001".into(),
        provider_email: None,
        display_name: Some("Alice".into()),
        preferred_username: Some("alice".into()),
        return_path: "/".into(),
        expires_at: t0() + secs(1800),
    }
}

fn identity(key: &str, subject: &str) -> NewIdentity {
    NewIdentity {
        account: account(key),
        provider_key: "github".into(),
        identity_namespace: "https://github.com".into(),
        subject: subject.into(),
        email_snapshot: Some("alice@example.com".into()),
        display_name_snapshot: None,
        linked_at: t0(),
    }
}

fn offer(key: &str, basis: LinkBasis) -> LinkOffer {
    LinkOffer {
        account: account(key),
        basis,
    }
}

#[tokio::test]
async fn connecting_fails_on_missing_tables() {
    let db = bare_db().await;
    let error = ExternalAuthFlowStore::connect(&db).await.unwrap_err();
    assert!(
        matches!(
            &error,
            ExternalAuthStoreError::SchemaOutdated(crate::SchemaGap::Table(table))
                if *table == crate::schema::external_auth_login_flows::TABLE
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("run the Forge migrations"));
}

#[test]
fn identity_hashes_separate_namespace_and_subject() {
    let id = |namespace: &str, subject: &str| IdentityHash::of(namespace, subject);
    assert_eq!(id("a", "b").as_str().len(), 64);
    assert_ne!(id("a\nb", "c"), id("a", "b\nc"));
    assert_ne!(id("ab", "c"), id("a", "bc"));
    assert_ne!(id("1:a", "b"), id("1", ":ab"));
    assert_ne!(id("a", "b"), id("a", "B"));
    assert_eq!(
        IdentityHash::parse(id("a", "b").as_str()),
        Some(id("a", "b"))
    );
    for malformed in ["", "zz", &"A".repeat(64), &"0".repeat(63)] {
        assert_eq!(IdentityHash::parse(malformed), None, "{malformed:?}");
    }
}

#[test]
fn entities_use_the_schema_names() {
    use crate::schema::{
        external_auth_identities as identities, external_auth_login_flows as login_flows,
        external_auth_pending_flows as pending_flows,
    };
    crate::schema::assert_entity_names(login::Entity, login_flows::TABLE, login_flows::COLUMNS);
    crate::schema::assert_entity_names(
        pending::Entity,
        pending_flows::TABLE,
        pending_flows::COLUMNS,
    );
    crate::schema::assert_entity_names(identity::Entity, identities::TABLE, identities::COLUMNS);
}

#[test]
fn login_flow_debug_hides_secrets() {
    let debug = format!("{:?}", login_flow("state", "browser"));
    assert!(!debug.contains("verifier") && !debug.contains("nonce\""));
}

#[tokio::test]
async fn login_flows_are_single_use_browser_bound_and_expire() {
    let db = db().await;
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    let flow = login_flow("state-1", "browser-1");
    store
        .insert_login_flow(&db, flow.clone(), t0())
        .await
        .unwrap();
    let browser = BrowserBinding::of;
    assert_eq!(
        with_transaction(&db, async |txn| store
            .consume_login_flow(txn, &flow.state, &browser("other"), t0())
            .await)
        .await
        .unwrap(),
        None,
        "another browser"
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .consume_login_flow(txn, &flow.state, &browser("browser-1"), t0() + secs(300))
            .await)
        .await
        .unwrap(),
        None,
        "expired at the deadline"
    );
    let consumed = with_transaction(&db, async |txn| {
        store
            .consume_login_flow(txn, &flow.state, &browser("browser-1"), t0() + secs(299))
            .await
    })
    .await
    .unwrap();
    assert_eq!(consumed, Some(flow.clone()));
    assert_eq!(
        with_transaction(&db, async |txn| store
            .consume_login_flow(txn, &flow.state, &browser("browser-1"), t0())
            .await)
        .await
        .unwrap(),
        None,
        "single use"
    );
}

#[tokio::test]
async fn pending_flows_are_browser_bound_and_consumed_once() {
    let db = db().await;
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    let flow = pending_flow("token-1", "browser-1");
    let hash = flow.flow.clone();
    store
        .insert_pending_flow(&db, flow.clone(), t0())
        .await
        .unwrap();
    let browser = BrowserBinding::of;
    let open = |offer| {
        Some(PendingFlowRecord {
            flow: flow.clone(),
            offer,
        })
    };
    assert_eq!(
        store
            .find_pending_flow(&db, &hash, &browser("other"), t0())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .lock_pending_flow(txn, &hash, &browser("other"), t0())
            .await)
        .await
        .unwrap(),
        None
    );
    assert_eq!(
        store
            .find_pending_flow(&db, &hash, &browser("browser-1"), t0())
            .await
            .unwrap(),
        open(None)
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .lock_pending_flow(txn, &hash, &browser("browser-1"), t0())
            .await)
        .await
        .unwrap(),
        open(None)
    );
}

#[tokio::test]
async fn link_offers_stand_only_on_live_flows_and_the_latest_wins() {
    let db = db().await;
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    let flow = pending_flow("token-1", "browser-1");
    let hash = flow.flow.clone();
    store
        .insert_pending_flow(&db, flow.clone(), t0())
        .await
        .unwrap();
    let browser = BrowserBinding::of;
    let open = |offer| {
        Some(PendingFlowRecord {
            flow: flow.clone(),
            offer,
        })
    };
    let by_email = offer("7", LinkBasis::ConfirmedEmail("alice@example.com".into()));
    assert_eq!(
        with_transaction(&db, async |txn| store
            .offer_link(txn, &hash, &by_email, t0())
            .await)
        .await
        .unwrap(),
        OfferOutcome::Offered
    );
    assert_eq!(
        store
            .find_pending_flow(&db, &hash, &browser("browser-1"), t0())
            .await
            .unwrap(),
        open(Some(by_email))
    );
    // A later offer replaces the account and the basis.
    let by_password = offer("8", LinkBasis::Password);
    for _ in 0..2 {
        assert_eq!(
            with_transaction(&db, async |txn| store
                .offer_link(txn, &hash, &by_password, t0())
                .await)
            .await
            .unwrap(),
            OfferOutcome::Offered,
            "offering the same link again still stands"
        );
    }
    assert_eq!(
        with_transaction(&db, async |txn| store
            .offer_link(txn, &hash, &by_password, t0() + secs(1800))
            .await)
        .await
        .unwrap(),
        OfferOutcome::FlowClosed,
        "an expired flow takes no offer"
    );
    assert_eq!(
        store
            .find_pending_flow(&db, &hash, &browser("browser-1"), t0())
            .await
            .unwrap(),
        open(Some(by_password.clone()))
    );
    assert!(
        !with_transaction(&db, async |txn| store
            .consume_pending_flow(txn, &hash, t0() + secs(1800))
            .await)
        .await
        .unwrap(),
        "expired at the deadline"
    );
    assert!(
        with_transaction(&db, async |txn| store
            .consume_pending_flow(txn, &hash, t0())
            .await)
        .await
        .unwrap()
    );
    assert!(
        !with_transaction(&db, async |txn| store
            .consume_pending_flow(txn, &hash, t0())
            .await)
        .await
        .unwrap()
    );
    assert_eq!(
        store
            .find_pending_flow(&db, &hash, &browser("browser-1"), t0())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .offer_link(txn, &hash, &by_password, t0())
            .await)
        .await
        .unwrap(),
        OfferOutcome::FlowClosed,
        "a consumed flow takes no offer"
    );
}

#[tokio::test]
async fn one_identity_links_to_one_account() {
    let db = db().await;
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    assert_eq!(
        with_transaction(&db, async |txn| store
            .insert_identity(txn, &identity("1", "1001"))
            .await)
        .await
        .unwrap(),
        IdentityOwner::ThisAccount
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .insert_identity(txn, &identity("2", "1001"))
            .await)
        .await
        .unwrap(),
        IdentityOwner::OtherAccount,
        "the first link stands"
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .insert_identity(txn, &identity("1", "1001"))
            .await)
        .await
        .unwrap(),
        IdentityOwner::ThisAccount,
        "relinking to the same account is a no-op"
    );
    let found = store
        .find_identity(&db, "https://github.com", "1001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.account, account("1"));
    assert_eq!(
        found.identity,
        IdentityHash::of("https://github.com", "1001")
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .touch_identity(
                txn,
                &IdentityRecord {
                    account: account("2"),
                    ..found.clone()
                },
                None,
                None,
                t0()
            )
            .await)
        .await
        .unwrap(),
        IdentityTouch::NoLongerLinked,
        "not linked to account 2"
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .touch_identity(
                txn,
                &IdentityRecord {
                    provider_key: "oidc".to_owned(),
                    ..found.clone()
                },
                None,
                None,
                t0()
            )
            .await)
        .await
        .unwrap(),
        IdentityTouch::NoLongerLinked,
        "a sign-in read through another provider does not touch this link"
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .touch_identity(
                txn,
                &found,
                Some("new@example.com"),
                Some("Alice A"),
                t0() + secs(5),
            )
            .await)
        .await
        .unwrap(),
        IdentityTouch::Recorded
    );
    let touched = store
        .find_identity(&db, "https://github.com", "1001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(touched.email_snapshot.as_deref(), Some("new@example.com"));
    assert_eq!(touched.last_login_at, Some(t0() + secs(5)));
}

#[tokio::test]
async fn identities_are_listed_and_unlinked_per_account() {
    let db = db().await;
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    let _ = with_transaction(&db, async |txn| {
        store.insert_identity(txn, &identity("1", "1001")).await
    })
    .await
    .unwrap();

    assert_eq!(
        with_transaction(&db, async |txn| store
            .insert_identity(txn, &identity("1", "1002"))
            .await)
        .await
        .unwrap(),
        IdentityOwner::ThisAccount
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .insert_identity(txn, &identity("2", "1003"))
            .await)
        .await
        .unwrap(),
        IdentityOwner::ThisAccount
    );
    let ones = store.list_identities(&db, &account("1")).await.unwrap();
    assert_eq!(ones.len(), 2);
    let first = IdentityHash::of("https://github.com", "1001");
    assert!(
        !store
            .delete_identity(&db, &account("2"), &first)
            .await
            .unwrap(),
        "not account 2's identity"
    );
    assert!(
        store
            .delete_identity(&db, &account("1"), &first)
            .await
            .unwrap()
    );
    assert_eq!(
        with_transaction(&db, async |txn| store
            .delete_account_identities(txn, &account("1"))
            .await)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        store
            .list_identities(&db, &account("2"))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn cleanup_removes_flows_expired_at_or_before_now() {
    let db = db().await;
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    store
        .insert_login_flow(&db, login_flow("s", "b"), t0())
        .await
        .unwrap();
    store
        .insert_pending_flow(&db, pending_flow("t", "b"), t0())
        .await
        .unwrap();
    let _ = with_transaction(&db, async |txn| {
        store.insert_identity(txn, &identity("1", "1")).await
    })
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
        store
            .list_identities(&db, &account("1"))
            .await
            .unwrap()
            .len(),
        1,
        "identities are not flows"
    );
}

/// An existing table without a column the store writes is reported by
/// name, before any write.
#[tokio::test]
async fn a_table_missing_a_column_is_a_typed_schema_error() {
    use crate::schema::external_auth_pending_flows as pending_flows;
    let db = bare_db().await;
    crate::schema::create_test_table(&db, login::Entity, &[]).await;
    crate::schema::create_test_table(&db, identity::Entity, &[]).await;
    db.execute_unprepared(
        "CREATE TABLE aster_forge_external_auth_pending_flows (flow_hash TEXT PRIMARY KEY, \
         browser_binding_hash TEXT, provider_key TEXT, identity_namespace TEXT, subject TEXT, \
         email TEXT, link_account TEXT, display_name TEXT, preferred_username TEXT, \
         return_path TEXT, created_at TEXT, expires_at TEXT, consumed_at TEXT)",
    )
    .await
    .unwrap();
    let error = ExternalAuthFlowStore::connect(&db).await.unwrap_err();
    assert!(
        matches!(
            &error,
            ExternalAuthStoreError::SchemaOutdated(crate::SchemaGap::Columns { table, columns })
                if *table == pending_flows::TABLE && *columns == [pending_flows::PROVIDER_EMAIL]
        ),
        "{error:?}"
    );
}

#[test]
fn account_keys_must_compare_byte_for_byte() {
    for bad in ["", " 1", "1 ", "a\tb", &"1".repeat(192)] {
        assert_eq!(AccountKey::new(bad), Err(InvalidAccountKey), "{bad:?}");
    }
    assert!(AccountKey::new("1".repeat(191)).is_ok());
}

#[test]
fn hashed_keys_hide_their_values_in_debug() {
    for debug in [
        format!("{:?}", StateHash::of("state")),
        format!("{:?}", BrowserBinding::of("browser")),
        format!("{:?}", FlowHash::of("token")),
        format!("{:?}", IdentityHash::of("ns", "subject")),
    ] {
        assert!(debug.ends_with("(..)"), "{debug}");
    }
}

#[test]
fn records_hide_addresses_subjects_and_names_in_debug() {
    let identity = IdentityRecord {
        identity: IdentityHash::of("https://issuer.example", "subject-secret"),
        account: account("account-42"),
        provider_key: "oidc".into(),
        identity_namespace: "https://issuer.example".into(),
        subject: "subject-secret".into(),
        email_snapshot: Some("alice@example.com".into()),
        display_name_snapshot: Some("Alice Person".into()),
        created_at: t0(),
        last_login_at: None,
    };
    let new = NewIdentity {
        account: account("account-42"),
        provider_key: "oidc".into(),
        identity_namespace: "https://issuer.example".into(),
        subject: "subject-secret".into(),
        email_snapshot: Some("alice@example.com".into()),
        display_name_snapshot: Some("Alice Person".into()),
        linked_at: t0(),
    };
    let flow = PendingFlow {
        provider_email: Some("alice@example.com".into()),
        display_name: Some("Alice Person".into()),
        ..pending_flow("token-secret", "browser-secret")
    };
    for debug in [
        format!("{identity:?}"),
        format!("{new:?}"),
        format!("{flow:?}"),
        format!(
            "{:?}",
            LinkBasis::ConfirmedEmail("alice@example.com".into())
        ),
        format!("{:?}", account("account-42")),
    ] {
        for hidden in [
            "alice",
            "subject-secret",
            "Alice Person",
            "account-42",
            "1001",
        ] {
            assert!(!debug.contains(hidden), "{debug} shows {hidden}");
        }
    }
}
