//! Real-driver coverage for verification tokens and cooldowns.
//!
//! `SQLite` semantics, boundaries and pause-point interleavings are covered by
//! the module's unit tests; these tests prove the `PostgreSQL`/`MySQL` paths:
//! the upsert that supersedes, fenced consumption under real concurrency,
//! cooldown decisions inside open transactions (including `MySQL`'s
//! repeatable-read snapshots) and that a refused cooldown insert does not
//! abort a `PostgreSQL` transaction.

use std::sync::{Arc, OnceLock};

use aster_forge_db::transaction::{begin, commit, with_transaction};
use aster_forge_db::verification::{
    CodeHashKey, CooldownDecision, CooldownKey, Lifetime, LinkSecret, VerificationCodePolicy,
    VerificationError, VerificationPurpose, VerificationRecord, VerificationStore,
    VerificationSubject, VerificationTarget,
};
use aster_forge_db::{DatabaseConfig, DbError, connect};
use aster_forge_db_migration::ForgeMigrator;
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use chrono::{DateTime, TimeZone, Utc};
use sea_orm_migration::MigratorTrait as _;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

const RESET: VerificationPurpose = VerificationPurpose::new("password_reset");
const CODE: VerificationPurpose = VerificationPurpose::new("login.email_code");
const TTL: Lifetime = Lifetime::from_secs(10 * 60);
const COOLDOWN: Lifetime = Lifetime::from_secs(60);
const RACERS: usize = 8;

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-verification"))
}

fn test_code_key() -> CodeHashKey {
    CodeHashKey::new(vec![7_u8; 32]).unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
}

fn subject(value: &str) -> VerificationSubject {
    VerificationSubject::new(value).unwrap()
}

async fn pool(url: &str) -> DatabaseConnection {
    connect(&DatabaseConfig {
        url: url.into(),
        pool_size: 12,
        retry_count: 0,
    })
    .await
    .expect("test database should connect")
}

/// The Forge tables, created by Forge's own migrations (the real DDL, with
/// its byte-exact key columns on `MySQL`).
async fn migrate(db: &DatabaseConnection) {
    ForgeMigrator::up(db, None).await.unwrap();
}

async fn reset(db: &DatabaseConnection) {
    for table in [
        "aster_forge_verification_tokens",
        "aster_forge_verification_cooldowns",
    ] {
        db.execute_unprepared(&format!("DELETE FROM {table}"))
            .await
            .unwrap();
    }
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<i64>(0)
        .unwrap()
}

/// Concurrent issues for one owner leave exactly one row and exactly one
/// secret that verifies; the target read back is the winner's.
/// Finds and consumes a link by its raw secret, on one connection.
async fn consume_secret<C: ConnectionTrait>(
    store: &VerificationStore,
    db: &C,
    purpose: VerificationPurpose,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<Option<VerificationRecord>, VerificationError> {
    let secret = LinkSecret::parse(secret).unwrap();
    match store.find_link(db, purpose, &secret, now).await? {
        Some(found) => store.consume_link(db, found, now).await,
        None => Ok(None),
    }
}

fn alice() -> CooldownKey {
    CooldownKey::new("alice@example.com")
}

async fn assert_concurrent_issues_supersede(db: &DatabaseConnection) {
    reset(db).await;
    let store = VerificationStore::connect(db, test_code_key())
        .await
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
    let racers = (0..RACERS).map(|index| {
        let (db, store, barrier) = (db.clone(), store.clone(), barrier.clone());
        tokio::spawn(async move {
            let target = VerificationTarget::new(format!("{index}@example.com")).unwrap();
            barrier.wait().await;
            let issued = store
                .issue_link(&db, RESET, &subject("42"), Some(&target), TTL, t0())
                .await
                .unwrap();
            (issued.into_secret(), target)
        })
    });
    let issued: Vec<_> = futures::future::join_all(racers)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        scalar(db, "SELECT COUNT(*) FROM aster_forge_verification_tokens").await,
        1
    );
    let mut live = Vec::new();
    for (secret, target) in &issued {
        let parsed = LinkSecret::parse(secret).unwrap();
        if let Some(found) = store.find_link(db, RESET, &parsed, t0()).await.unwrap() {
            assert_eq!(found.record().target.as_ref(), Some(target));
            live.push(secret.clone());
        }
    }
    assert_eq!(live.len(), 1, "exactly one issue is live");
}

/// Concurrent consumers of one link, each in its own transaction: exactly one
/// wins.
async fn assert_concurrent_consumers_have_one_winner(db: &DatabaseConnection) {
    for _ in 0..5 {
        reset(db).await;
        let store = VerificationStore::connect(db, test_code_key())
            .await
            .unwrap();
        let secret = store
            .issue_link(db, RESET, &subject("42"), None, TTL, t0())
            .await
            .unwrap()
            .into_secret();
        let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
        let consumers = (0..RACERS).map(|_| {
            let (db, store, barrier, secret) =
                (db.clone(), store.clone(), barrier.clone(), secret.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                with_transaction(&db, async |txn| {
                    Ok::<_, DbError>(
                        consume_secret(&store, txn, RESET, &secret, t0())
                            .await
                            .unwrap()
                            .is_some(),
                    )
                })
                .await
                .unwrap()
            })
        });
        let winners = futures::future::join_all(consumers)
            .await
            .into_iter()
            .filter(|won| *won.as_ref().unwrap())
            .count();
        assert_eq!(winners, 1);
    }
}

/// Concurrent wrong codes are all counted: with a budget of `RACERS + 1`,
/// `RACERS` concurrent misses leave exactly one attempt, which the right code
/// then uses.
async fn assert_concurrent_code_misses_are_counted_exactly(db: &DatabaseConnection) {
    reset(db).await;
    let store = VerificationStore::connect(db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    let attempts = u8::try_from(RACERS + 1).unwrap();
    let policy = VerificationCodePolicy::new(6, attempts, TTL).unwrap();
    let code = store
        .issue_code(db, CODE, &flow, None, policy, t0())
        .await
        .unwrap()
        .into_secret();
    let wrong = if code == "000000" { "000001" } else { "000000" };
    let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
    let misses = (0..RACERS).map(|_| {
        let (db, store, barrier, flow) = (db.clone(), store.clone(), barrier.clone(), flow.clone());
        tokio::spawn(async move {
            barrier.wait().await;
            store
                .consume_code(&db, CODE, &flow, wrong, t0())
                .await
                .unwrap()
        })
    });
    for miss in futures::future::join_all(misses).await {
        assert!(miss.unwrap().is_none());
    }
    let attempts_left: i32 = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT attempts_left FROM aster_forge_verification_tokens",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(attempts_left, 1);
    assert!(
        store
            .consume_code(db, CODE, &flow, &code, t0())
            .await
            .unwrap()
            .is_some()
    );
}

/// Concurrent cooldown starts, each in its own open transaction that commits
/// afterwards: exactly one is allowed, whether the row exists or not.
async fn assert_concurrent_cooldowns_allow_one(db: &DatabaseConnection) {
    reset(db).await;
    let store = VerificationStore::connect(db, test_code_key())
        .await
        .unwrap();
    for round in 0..3 {
        // Round 0 races on a missing row (insert), later rounds on an expired
        // one (conditional update).
        let at = t0() + chrono::Duration::minutes(2 * round);
        let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
        let starts = (0..RACERS).map(|_| {
            let (db, store, barrier) = (db.clone(), store.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                with_transaction(&db, async |txn| {
                    Ok::<_, DbError>(
                        store
                            .try_start_cooldown(txn, RESET, &alice(), COOLDOWN, at)
                            .await
                            .unwrap(),
                    )
                })
                .await
                .unwrap()
            })
        });
        let decisions: Vec<_> = futures::future::join_all(starts)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            decisions
                .iter()
                .filter(|decision| **decision == CooldownDecision::Allowed)
                .count(),
            1,
            "round {round}: {decisions:?}"
        );
        assert!(decisions.iter().all(|decision| matches!(
            decision,
            CooldownDecision::Allowed
                | CooldownDecision::CoolingDown {
                    retry_after_seconds: 60
                }
        )));
    }
}

/// A transaction whose snapshot predates another request's committed cooldown
/// still sees it (the bypass a plain repeatable-read read would allow), and a
/// refused start leaves the transaction usable.
async fn assert_old_snapshots_see_committed_cooldowns(db: &DatabaseConnection) {
    reset(db).await;
    let store = VerificationStore::connect(db, test_code_key())
        .await
        .unwrap();
    let txn = begin(db).await.unwrap();
    // Establish the snapshot before the other request commits.
    let _ = txn
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_verification_cooldowns",
        ))
        .await
        .unwrap();
    assert_eq!(
        store
            .try_start_cooldown(db, RESET, &alice(), COOLDOWN, t0())
            .await
            .unwrap(),
        CooldownDecision::Allowed
    );
    assert_eq!(
        store
            .try_start_cooldown(
                &txn,
                RESET,
                &alice(),
                COOLDOWN,
                t0() + chrono::Duration::seconds(10)
            )
            .await
            .unwrap(),
        CooldownDecision::CoolingDown {
            retry_after_seconds: 50
        }
    );
    // The transaction is still usable after the refused insert.
    let _issued = store
        .issue_link(&txn, RESET, &subject("42"), None, TTL, t0())
        .await
        .unwrap();
    commit(txn).await.unwrap();
    assert_eq!(
        scalar(db, "SELECT COUNT(*) FROM aster_forge_verification_tokens").await,
        1
    );
}

/// Supersession by upsert keeps one row per owner on this backend, and
/// expiry and cleanup boundaries match `SQLite`'s.
async fn assert_boundaries(db: &DatabaseConnection) {
    reset(db).await;
    let store = VerificationStore::connect(db, test_code_key())
        .await
        .unwrap();
    let deadline = t0() + chrono::Duration::minutes(10);
    for (at, live) in [
        (deadline - chrono::Duration::microseconds(1), true),
        (deadline, false),
    ] {
        let secret = store
            .issue_link(db, RESET, &subject("42"), None, TTL, t0())
            .await
            .unwrap()
            .into_secret();
        assert_eq!(
            consume_secret(&store, db, RESET, &secret, at)
                .await
                .unwrap()
                .is_some(),
            live,
            "{at}"
        );
    }
    assert_eq!(
        store
            .delete_expired(db, deadline - chrono::Duration::microseconds(1))
            .await
            .unwrap(),
        0
    );
    assert_eq!(store.delete_expired(db, deadline).await.unwrap(), 1);
}

/// Subjects differing only in case or accents are separate owners on every
/// backend (`MySQL`'s default collation would merge them).
async fn assert_subjects_compare_byte_for_byte(db: &DatabaseConnection) {
    reset(db).await;
    let store = VerificationStore::connect(db, test_code_key())
        .await
        .unwrap();
    let mut secrets = Vec::new();
    for owner in ["abc", "Abc", "ABC", "abé"] {
        secrets.push(
            store
                .issue_link(db, RESET, &subject(owner), None, TTL, t0())
                .await
                .unwrap()
                .into_secret(),
        );
    }
    assert_eq!(
        scalar(db, "SELECT COUNT(*) FROM aster_forge_verification_tokens").await,
        4
    );
    assert!(store.revoke(db, RESET, &subject("abc")).await.unwrap());
    for (index, secret) in secrets.iter().enumerate() {
        assert_eq!(
            consume_secret(&store, db, RESET, secret, t0())
                .await
                .unwrap()
                .is_some(),
            index != 0,
            "{index}"
        );
    }
}

/// One identity links to one account on every backend: a second account's
/// link reads back the first owner (`MySQL` reports a no-op conflict as an
/// affected row, so the owner is read back, not inferred).
async fn assert_identity_links_are_exclusive(db: &DatabaseConnection) {
    use aster_forge_db::external_auth::{
        AccountKey, ExternalAuthFlowStore, IdentityOwner, NewIdentity,
    };
    let store = ExternalAuthFlowStore::connect(db).await.unwrap();
    let key = |account: &str| AccountKey::new(account).unwrap();
    let link = |account: &str, subject: &str| NewIdentity {
        account: key(account),
        provider_key: "oidc".into(),
        identity_namespace: "https://issuer.example".into(),
        subject: subject.into(),
        email_snapshot: None,
        display_name_snapshot: None,
        linked_at: t0(),
    };
    assert_eq!(
        store
            .insert_identity(db, &link("Abc", "subject-1"))
            .await
            .unwrap(),
        IdentityOwner::ThisAccount
    );
    assert_eq!(
        store
            .insert_identity(db, &link("abc", "subject-1"))
            .await
            .unwrap(),
        IdentityOwner::OtherAccount,
        "an account key differing only in case is another account"
    );
    assert_eq!(
        store
            .insert_identity(db, &link("Abc", "subject-1"))
            .await
            .unwrap(),
        IdentityOwner::ThisAccount
    );
    assert_eq!(
        store.list_identities(db, &key("abc")).await.unwrap().len(),
        0
    );
    assert_eq!(
        store.list_identities(db, &key("Abc")).await.unwrap().len(),
        1
    );
    // Provider subjects differing only in case or accents are distinct
    // identities, each linked to its own account (`MySQL`'s default
    // collation would match them to one another).
    for (account, subject) in [("10", "Abc"), ("11", "abc"), ("12", "abç")] {
        assert_eq!(
            store
                .insert_identity(db, &link(account, subject))
                .await
                .unwrap(),
            IdentityOwner::ThisAccount,
            "{subject}"
        );
    }
    for (account, subject) in [("10", "Abc"), ("11", "abc"), ("12", "abç")] {
        let found = store
            .find_identity(db, "https://issuer.example", subject)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (found.account, found.subject.as_str()),
            (key(account), subject)
        );
    }
}

/// A product's legacy providers and identities tables, with three identities
/// whose subjects differ only in case or accents.
async fn create_legacy_identity_tables(db: &DatabaseConnection) {
    use sea_orm_migration::sea_orm::DatabaseBackend;

    let backend = db.get_database_backend();
    let (timestamp, text) = match backend {
        DatabaseBackend::MySql => ("TIMESTAMP(6)", "VARCHAR(255)"),
        _ => ("TIMESTAMPTZ", "VARCHAR(255)"),
    };
    db.execute_unprepared(&format!(
        "CREATE TABLE external_auth_providers (id BIGINT PRIMARY KEY, {key} {text} NOT NULL)",
        key = if backend == DatabaseBackend::MySql {
            "`key`"
        } else {
            "\"key\""
        },
    ))
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "CREATE TABLE external_auth_identities (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, \
         provider_id BIGINT NOT NULL, identity_namespace {text} NOT NULL, \
         subject {text} NOT NULL, email_snapshot {text}, display_name_snapshot {text}, \
         created_at {timestamp} NOT NULL, updated_at {timestamp} NOT NULL, \
         last_login_at {timestamp})"
    ))
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "INSERT INTO external_auth_providers (id, {key}) VALUES (1, 'github'), (2, 'oidc')",
        key = if backend == DatabaseBackend::MySql {
            "`key`"
        } else {
            "\"key\""
        },
    ))
    .await
    .unwrap();
    for (id, user, provider, subject) in [(1, 20, 1, "Abc"), (2, 21, 1, "abc"), (3, 22, 2, "abç")]
    {
        db.execute_unprepared(&format!(
            "INSERT INTO external_auth_identities (id, user_id, provider_id, \
             identity_namespace, subject, email_snapshot, display_name_snapshot, created_at, \
             updated_at, last_login_at) VALUES ({id}, {user}, {provider}, \
             'https://legacy.example', '{subject}', NULL, NULL, '2026-01-02 03:04:05.123456', \
             '2026-01-03 03:04:05', NULL)"
        ))
        .await
        .unwrap();
    }
}

/// The legacy identity import on the real drivers: provider keys come from the
/// providers table, subjects differing only in case or accents stay distinct
/// identities, and on `PostgreSQL` a quoted column differing from an expected
/// one only in case is refused before anything is copied.
async fn assert_legacy_identities_import(db: &DatabaseConnection) {
    use aster_forge_db::external_auth::{AccountKey, ExternalAuthFlowStore};
    use aster_forge_db_migration::legacy::{
        LegacyIdentityImport, LegacyImportError, LegacyImportOutcome,
    };
    use sea_orm_migration::SchemaManager;
    use sea_orm_migration::sea_orm::DatabaseBackend;

    let backend = db.get_database_backend();
    create_legacy_identity_tables(db).await;
    let manager = SchemaManager::new(db);

    if backend == DatabaseBackend::Postgres {
        db.execute_unprepared(
            "ALTER TABLE external_auth_identities ADD COLUMN \"SUBJECT\" VARCHAR(255)",
        )
        .await
        .unwrap();
        match LegacyIdentityImport::new().run(&manager).await {
            Err(LegacyImportError::ShapeMismatch { unexpected, .. }) => {
                assert_eq!(unexpected, ["SUBJECT"]);
            }
            other => panic!("case-variant column: {other:?}"),
        }
        assert!(manager.has_table("external_auth_identities").await.unwrap());
        db.execute_unprepared("ALTER TABLE external_auth_identities DROP COLUMN \"SUBJECT\"")
            .await
            .unwrap();
    }

    assert_eq!(
        LegacyIdentityImport::new().run(&manager).await.unwrap(),
        LegacyImportOutcome::Imported {
            inserted: 3,
            already_present: 0
        }
    );
    assert!(!manager.has_table("external_auth_identities").await.unwrap());
    assert!(manager.has_table("external_auth_providers").await.unwrap());
    let store = ExternalAuthFlowStore::connect(db).await.unwrap();
    for (account, subject, provider) in [
        ("20", "Abc", "github"),
        ("21", "abc", "github"),
        ("22", "abç", "oidc"),
    ] {
        let found = store
            .find_identity(db, "https://legacy.example", subject)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            found.account,
            AccountKey::new(account).unwrap(),
            "{subject}"
        );
        assert_eq!(found.subject, subject);
        assert_eq!(found.provider_key, provider, "{subject}");
    }
    db.execute_unprepared("DROP TABLE external_auth_providers")
        .await
        .unwrap();
}

/// Concurrent callbacks of one sign-in, each in its own transaction: exactly
/// one consumes the login flow.
async fn assert_concurrent_callbacks_consume_a_login_flow_once(db: &DatabaseConnection) {
    use aster_forge_db::external_auth::{
        BrowserBinding, ExternalAuthFlowStore, LoginFlowRecord, StateHash,
    };
    let store = ExternalAuthFlowStore::connect(db).await.unwrap();
    for round in 0..5 {
        let flow = LoginFlowRecord {
            state: StateHash::of(&format!("state-{round}")),
            browser: BrowserBinding::of("browser"),
            provider_key: "oidc".into(),
            nonce: None,
            pkce_verifier: None,
            redirect_uri: "https://app.example/cb".into(),
            return_path: "/".into(),
            expires_at: t0() + chrono::Duration::minutes(5),
        };
        store
            .insert_login_flow(db, flow.clone(), t0())
            .await
            .unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
        let racers: Vec<_> = (0..RACERS)
            .map(|_| {
                let (db, store, barrier, flow) =
                    (db.clone(), store.clone(), barrier.clone(), flow.clone());
                tokio::spawn(async move {
                    barrier.wait().await;
                    with_transaction(&db, async |txn| {
                        Ok::<_, DbError>(
                            store
                                .consume_login_flow(txn, &flow.state, &flow.browser, t0())
                                .await
                                .unwrap()
                                .is_some(),
                        )
                    })
                    .await
                    .unwrap()
                })
            })
            .collect();
        let winners = futures::future::join_all(racers)
            .await
            .into_iter()
            .filter(|won| *won.as_ref().unwrap())
            .count();
        assert_eq!(winners, 1, "round {round}");
    }
}

async fn run_all(db: &DatabaseConnection) {
    // Before the migration no store connects; after it, every one does.
    assert!(matches!(
        VerificationStore::connect(db, test_code_key()).await,
        Err(VerificationError::SchemaOutdated(_))
    ));
    migrate(db).await;
    let _ = VerificationStore::connect(db, test_code_key())
        .await
        .unwrap();
    let _ = aster_forge_db::external_auth::ExternalAuthFlowStore::connect(db)
        .await
        .unwrap();
    assert_boundaries(db).await;
    assert_subjects_compare_byte_for_byte(db).await;
    assert_concurrent_issues_supersede(db).await;
    assert_concurrent_consumers_have_one_winner(db).await;
    assert_concurrent_code_misses_are_counted_exactly(db).await;
    assert_concurrent_cooldowns_allow_one(db).await;
    assert_old_snapshots_see_committed_cooldowns(db).await;
    assert_identity_links_are_exclusive(db).await;
    assert_concurrent_callbacks_consume_a_login_flow_once(db).await;
    assert_legacy_identities_import(db).await;
}

#[tokio::test]
async fn postgres_verification_tokens_and_cooldowns() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_verification").await;
    let db = pool(database.url()).await;
    run_all(&db).await;
    db.close().await.expect("pool should close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_verification_tokens_and_cooldowns() {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = format!(
        "forge_verification_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    container.remember_resource(&name);
    let root = sea_orm_migration::sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
        .await
        .expect("create database");
    let db = pool(&container.database_url(&name)).await;
    run_all(&db).await;
    db.close().await.expect("pool should close");
    root.execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .await
        .expect("drop database");
    root.close().await.expect("close root");
    container.forget_resource(&name);
}
