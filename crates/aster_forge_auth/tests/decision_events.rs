//! The DEBUG decision events of the cooldown and MFA stores (#294), on `SQLite`: each decision is
//! one event with its classification fields, and no event carries a secret, a code, a subject or
//! an address. The verification token store's are its own tests' (it is crate-private).
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

#[expect(
    dead_code,
    reason = "the shared support module serves the other store targets too"
)]
mod account_support;
#[expect(
    dead_code,
    unused_imports,
    unused_macros,
    reason = "the shared support module serves the other store targets too"
)]
mod database_support;
mod no_email_codes_support;

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use account_support::seed_accounts;
use aster_forge_auth::accounts::AccountStore;
use aster_forge_auth::mfa::{
    ImportedTotp, MfaSecretKeys, MfaStore, SecondFactorBudget, SecondFactorOutcome, TotpImport,
    TotpImportSecret,
};
use aster_forge_auth::sign_in::{FirstFactor, PasskeyVerification, SecondFactorInput, SignInLock};
use aster_forge_auth::stage::Cooldown;
use aster_forge_auth::verification::{
    Allowance, AllowanceDecision, CooldownKey, CooldownPeriod, CooldownStore, CooldownSubject,
    VerificationPurpose,
};
use aster_forge_auth::{AccountId, AuthConnection};
use aster_forge_cache::{
    CacheMetrics, GcraFallback, GcraLimitConfig, GcraLimiter, MemoryCache, RedisEvictionPolicy,
};
use aster_forge_crypto::MasterKey;
use aster_forge_db::schema::{ForgeReady, ForgeStore};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{ManualClock, TimeSource};
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, lock};
use sea_orm::DatabaseConnection;

/// 2027-01-15T08:00:00Z, the start of a TOTP step.
const T0: i64 = 1_800_000_000;
const ALICE: AccountId = AccountId::new(7);
const RESET: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.password-reset"));
/// RFC 6238's SHA-1 key: a secret whose codes are known.
const FIXED: &[u8] = b"12345678901234567890";

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

fn master() -> MasterKey {
    MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2)).expect("master key")
}

async fn ready(db: &DatabaseConnection, clock: Arc<dyn TimeSource>) -> ForgeReady {
    let ready = run_product_migrations::<NoProduct>(
        db,
        no_email_codes_support::with_flow_tables(
            ForgeMigrations::new()
                .extend(aster_forge_auth::accounts::migrations())
                .extend(aster_forge_auth::mfa::migrations()),
        ),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
    .expect("migrate");
    seed_accounts(db, &[ALICE]).await;
    ready
}

/// The events with `message`, in order.
fn named<'a>(events: &'a [CapturedEvent], message: &str) -> Vec<&'a CapturedEvent> {
    events
        .iter()
        .filter(|event| event.message == message)
        .collect()
}

#[tokio::test]
async fn cooldowns_log_each_decision_with_the_wait() {
    let (database, db) = Backend::Sqlite.open().await;
    let ready = ready(&db, Arc::new(ManualClock::new(at(T0)))).await;
    let store = CooldownStore::connect(&ready, CooldownKey::derive(&master())).expect("store");
    let address = aster_forge_validation::email::NormalizedEmail::parse("canary@example.com")
        .expect("address");
    let period = CooldownPeriod::secs::<60>();
    let logs = CapturedLogs::new();

    logs.capture_future(async {
        for expected in [
            AllowanceDecision::Taken,
            AllowanceDecision::UsedUp {
                retry_after: std::time::Duration::from_mins(1),
            },
        ] {
            let decision = with_transaction(&AuthConnection::new(&db), async |auth| {
                store
                    .try_take_in(
                        &auth.advance::<Cooldown>(),
                        &RESET,
                        &[CooldownSubject::Address(&address)],
                        &Allowance::one_per(period),
                    )
                    .await
            })
            .await
            .expect("start");
            assert_eq!(decision, expected);
        }
    })
    .await;

    let events = logs.events();
    let decided = named(&events, "verification allowance decided");
    assert_eq!(decided.len(), 2);
    assert_eq!(decided[0].field("decision"), Some("taken"));
    assert_eq!(decided[0].field("retry_after_ms"), None);
    assert_eq!(decided[1].field("decision"), Some("used_up"));
    assert_eq!(decided[1].field("retry_after_ms"), Some("60000"));
    assert!(
        decided
            .iter()
            .all(|event| event.field("purpose") == Some("com.astercosm.test.password-reset"))
    );
    assert!(!logs.text().contains("canary"));
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn second_factor_checks_log_the_outcome_and_never_the_code() {
    let (database, db) = Backend::Sqlite.open().await;
    let clock = Arc::new(ManualClock::new(at(T0)));
    let ready = ready(&db, clock.clone()).await;
    let accounts = AccountStore::connect(&ready, ()).expect("account store");
    let keys = MfaSecretKeys::new(MasterKey::generate());
    let store = MfaStore::connect(&ready, keys.clone()).expect("store");
    let flows =
        no_email_codes_support::flows(&ready, &db, keys.clone(), &master(), clock.clone()).await;
    let totp_import = TotpImport::new(keys, aster_forge_db::clock::Clock::new(clock.clone()));
    let limiter = GcraLimiter::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        RedisEvictionPolicy::RequireNoEviction,
        clock.clone(),
    )
    .await
    .expect("limiter");
    // One attempt, then one every hour: the second check is limited.
    let budget = SecondFactorBudget::new(
        limiter,
        GcraLimitConfig::new(
            NonZeroU64::new(3_600).expect("seconds"),
            NonZeroU32::new(1).expect("burst"),
        )
        .expect("limit"),
        ReverseDns::new("com.astercosm.test.mfa-events"),
        GcraFallback::Local,
    );
    let logs = CapturedLogs::new();

    logs.capture_future(async {
        totp_import
            .run(
                &sea_orm_migration::SchemaManager::new(&db),
                vec![ImportedTotp::new(
                    ALICE,
                    TotpImportSecret::new(FIXED.to_vec()),
                    at(T0),
                    None,
                )],
            )
            .await
            .expect("import");
        for expected in [SecondFactorOutcome::Rejected.as_str(), "limited"] {
            let account = accounts
                .find_in(&db, ALICE)
                .await
                .expect("find")
                .expect("seeded");
            let first = FirstFactor::passkey(&account, PasskeyVerification::PresenceOnly);
            let decided = with_transaction(&AuthConnection::new(&db), async |auth| {
                let SignInLock::Pending(pending) = accounts
                    .lock_first_factor(auth, &first)
                    .await
                    .expect("lock")
                else {
                    panic!("the account may sign in");
                };
                no_email_codes_support::second_factor_in(
                    &flows,
                    &store,
                    pending.advance::<aster_forge_auth::stage::Flow>(),
                    SecondFactorInput::Totp("canary"),
                    &budget,
                )
                .await
                .map(|decision| decision.as_str())
            })
            .await
            .expect("verify");
            assert_eq!(decided, expected);
        }
    })
    .await;

    let events = logs.events();
    let checked = named(&events, "second factor checked");
    assert_eq!(checked.len(), 2);
    assert!(
        checked
            .iter()
            .all(|event| event.field("operation") == Some("verify_totp")
                && event.field("account_id") == Some("7"))
    );
    assert_eq!(checked[0].field("outcome"), Some("rejected"));
    assert_eq!(checked[1].field("outcome"), Some("limited"));
    let wait_ms: u64 = checked[1]
        .field("retry_after_ms")
        .expect("wait")
        .parse()
        .expect("ms");
    assert!((1..=3_600_000).contains(&wait_ms), "{wait_ms}");
    assert!(!logs.text().contains("canary"));
    db.close().await.expect("close");
    database.cleanup().await;
}
