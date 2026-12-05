//! The verification token table through the public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`). The table is created only by the
//! auth domain's migrations, through `run_product_migrations`. A hand-set clock throughout.
//!
//! - **Startup contract**: the set makes the store ready, reruns are no-ops, and without it the
//!   store refuses to connect naming the table.
//! - **Issue**: no secret in any column, codes keyed (not a plain SHA-256), supersession, re-issue
//!   after consumption, purpose and subject binding, the account witness.
//! - **Expiry and attempts**: `expires_at - 1` live and `expires_at` dead, the lifetime cap,
//!   attempt counting, malformed codes, a rollback restoring an attempt.
//! - **Concurrency**: one winner among concurrent consumers; concurrent issues all complete; the
//!   clock read after a lock wait (D1, `PostgreSQL` and `MySQL`, the wait seen in the lock-wait
//!   view); forced interleavings (pause points) of a consumer holding the row against a re-issue
//!   and a re-issue fencing a found link.
//! - **Cleanup**: revocation, account deletion, bounded expiry deletion; D6 error texts.

mod database_support;

use std::num::NonZeroU32;
use std::sync::Arc;
#[cfg(feature = "database-container-tests")]
use std::time::Duration;

use aster_forge_auth::stage::Token;
use aster_forge_auth::verification::{
    CodeHashKey, CodePolicy, CodeVerdict, IssuedCode, IssuedLink, Lifetime, LinkSecret,
    VerificationField, VerificationFieldProblem, VerificationKind, VerificationPurpose,
    VerificationStoreError, VerificationSubject, VerificationTarget, VerificationTokenStore,
};
use aster_forge_auth::{AccountId, DOMAIN, with_auth_transaction};
use aster_forge_db::interleave::Scenario;
use aster_forge_db::schema::{ForgeReady, ForgeStore, ReverseDns, SchemaGap};
use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};
use aster_forge_utils::time::Clock;
use chrono::{DateTime, Utc};
#[cfg(feature = "database-container-tests")]
use database_support::LockAwareClock;
use database_support::{Backend, NoProduct, TestDatabase, lock};
use hmac::{Hmac, KeyInit as _, Mac as _};
#[cfg(feature = "database-container-tests")]
use sea_orm::DatabaseBackend;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use sea_orm_migration::prelude::SchemaManager;
use sha2::Sha256;

const TABLE: &str = "aster_forge_auth_verification_tokens";
/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;
const ALICE: AccountId = AccountId::new(7);
const BOB: AccountId = AccountId::new(8);
const RESET: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.password-reset"));
const EMAIL_CHANGE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.email-change"));
const EMAIL_CODE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.test.email-code"));

// --- Clock, store, transactions -----------------------------------------------------------------

/// A clock set by hand in whole Unix seconds, over utils' `ManualClock` (#219): the tests count
/// seconds, the store reads microseconds.
struct ManualClock(aster_forge_utils::time::ManualClock);

impl ManualClock {
    fn at(seconds: i64) -> Arc<Self> {
        Arc::new(Self(aster_forge_utils::time::ManualClock::new(at(seconds))))
    }

    fn set(&self, seconds: i64) {
        self.0.set(at(seconds));
    }

    fn advance(&self, seconds: i64) {
        self.0.advance(chrono::TimeDelta::seconds(seconds));
    }

    /// Moves the clock by `micros` microseconds, backwards for a negative value.
    fn advance_micros(&self, micros: i64) {
        self.0.advance(chrono::TimeDelta::microseconds(micros));
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

fn ttl(seconds: u32) -> Lifetime {
    Lifetime::from_secs(seconds).expect("lifetime")
}

fn policy(attempts: u8) -> CodePolicy {
    CodePolicy::new(6, attempts, ttl(600)).expect("policy")
}

const KEY: [u8; 32] = [0x42; 32];

fn key() -> CodeHashKey {
    CodeHashKey::new(&KEY).expect("key")
}

/// The product startup with the auth domain extended.
async fn migrate(db: &DatabaseConnection) -> Result<ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::verification::migrations()),
        &lock(),
    )
    .await
}

async fn ready_store(database: &TestDatabase) -> VerificationTokenStore {
    let ready = migrate(&database.db).await.expect("migrate");
    VerificationTokenStore::connect_with(&ready, key()).expect("store")
}

type Outcome<T> = Result<T, VerificationStoreError>;

/// Runs one token operation in its own `with_auth_transaction` call holding `$account` (the
/// product's account lock is omitted: Forge has no account table), with `$subject` the account's
/// subject and `$token` the `Token` stage. `Ok` commits; evaluates to the callback's result.
macro_rules! as_account {
    ($db:expr, $account:expr, |$subject:ident, $token:ident| $body:expr) => {{
        with_auth_transaction($db, async |auth| {
            let held = auth.account_locked($account);
            let $subject = VerificationSubject::account_of(&held)?;
            let $token = held.advance::<Token>();
            $body.await
        })
        .await
    }};
}

/// One token operation in an anonymous `with_auth_transaction` call (no account held).
macro_rules! anonymous {
    ($db:expr, |$token:ident| $body:expr) => {{
        with_auth_transaction($db, async |auth| {
            let $token = auth.advance::<Token>();
            $body.await
        })
        .await
    }};
}

async fn account_subject(db: &DatabaseConnection, account: AccountId) -> VerificationSubject {
    with_auth_transaction(db, async |auth| {
        VerificationSubject::account_of(&auth.account_locked(account))
    })
    .await
    .expect("subject")
}

async fn issue_link(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    clock: &ManualClock,
    account: AccountId,
    purpose: &VerificationPurpose,
    target: Option<&VerificationTarget>,
) -> IssuedLink {
    as_account!(db, account, |subject, token| store.issue_link_in(
        &token,
        clock,
        purpose,
        &subject,
        target,
        ttl(600)
    ))
    .expect("issue link")
}

async fn issue_code(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    clock: &ManualClock,
    account: AccountId,
    attempts: u8,
) -> IssuedCode {
    as_account!(db, account, |subject, token| store.issue_code_in(
        &token,
        clock,
        &EMAIL_CODE,
        &subject,
        None,
        policy(attempts)
    ))
    .expect("issue code")
}

/// Finds and consumes a link in one go, as a confirmation does: `None` when either step refuses.
async fn confirm_link(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    clock: &ManualClock,
    purpose: &VerificationPurpose,
    secret: &str,
) -> Option<aster_forge_auth::verification::VerificationRecord> {
    let secret = LinkSecret::parse(secret)?;
    let found = store
        .find_link(clock, purpose, &secret)
        .await
        .expect("find")?;
    let account = found.subject().account().expect("an account link");
    as_account!(db, account, |_subject, token| store
        .consume_link_in(&token, clock, found))
    .expect("consume link")
}

async fn consume_code(
    db: &DatabaseConnection,
    store: &VerificationTokenStore,
    clock: &ManualClock,
    account: AccountId,
    input: &str,
) -> CodeVerdict {
    as_account!(db, account, |subject, token| store.consume_code_in(
        &token,
        clock,
        &EMAIL_CODE,
        &subject,
        input
    ))
    .expect("consume code")
}

/// A code of six digits that is not `code`.
fn wrong(code: &str) -> String {
    let first = code.as_bytes()[0];
    let replaced = if first == b'9' {
        '0'
    } else {
        char::from(first + 1)
    };
    format!("{replaced}{}", &code[1..])
}

async fn attempts_left(
    store: &VerificationTokenStore,
    clock: &ManualClock,
    subject: &VerificationSubject,
) -> Option<u8> {
    store
        .find_pending(clock, &EMAIL_CODE, subject)
        .await
        .expect("pending")
        .map(|pending| pending.attempts_left())
}

/// Every text column of every row, for checks that a secret is stored nowhere.
async fn stored_text(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT subject, purpose, kind, token_hash, target, binding, issue_id FROM {TABLE}"
        ),
    ))
    .await
    .expect("select")
    .iter()
    .flat_map(|row| {
        (0..7).filter_map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
    })
    .collect()
}

/// The stored `token_hash` of one purpose and subject.
async fn stored_hash(
    db: &DatabaseConnection,
    subject: &VerificationSubject,
    purpose: &VerificationPurpose,
) -> String {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT token_hash FROM {TABLE} WHERE subject = '{}' AND purpose = '{}'",
            subject.as_str(),
            purpose.as_str()
        ),
    ))
    .await
    .expect("select")
    .expect("a row")
    .try_get_by_index::<String>(0)
    .expect("hash")
}

async fn row_count(db: &DatabaseConnection) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {TABLE}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count")
}

async fn has_table(db: &DatabaseConnection) -> bool {
    SchemaManager::new(db)
        .has_table(TABLE)
        .await
        .expect("table check")
}

// --- Startup contract ---------------------------------------------------------------------------

/// The set creates the table, the store connects, and a rerun changes nothing. Without the set
/// the store refuses to connect, naming the table and the domain, and nothing is created.
async fn the_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = VerificationTokenStore::connect_with(&ready, key()).expect_err("not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.auth`'s migrations"),
        "{error}"
    );
    assert!(!has_table(&database.db).await);

    let ready = migrate(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::schema::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE, "aster_forge_auth_verification_cooldowns"]
    );
    assert_eq!(<VerificationTokenStore as ForgeStore>::DOMAIN, DOMAIN);
    let store = VerificationTokenStore::connect_with(&ready, key()).expect("store");
    let clock = ManualClock::at(T0);
    issue_link(&database.db, &store, &clock, ALICE, &RESET, None).await;
    let rerun = migrate(&database.db).await.expect("rerun");
    VerificationTokenStore::connect_with(&rerun, key()).expect("store again");
    assert_eq!(row_count(&database.db).await, 1, "the rerun kept the data");
    database.cleanup().await;
}

// --- Issue --------------------------------------------------------------------------------------

/// A link round-trips with its target and binding, and is consumed once; no column holds the
/// secret.
async fn links_are_single_use_and_never_stored(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let target = VerificationTarget::new("new@example.com")
        .and_then(|target| target.with_binding("old@example.com"))
        .expect("target");
    let issued = issue_link(db, &store, &clock, ALICE, &EMAIL_CHANGE, Some(&target)).await;
    assert_eq!(issued.expires_at(), at(T0 + 600));
    let secret = issued.secret().expose().to_owned();
    for text in stored_text(db).await {
        assert!(!text.contains(&secret), "the secret is stored: {text}");
    }
    assert_eq!(format!("{:?}", issued.secret()), "LinkSecret(..)");
    assert!(!format!("{issued:?}").contains(&secret));

    let pending = store
        .find_pending(&*clock, &EMAIL_CHANGE, &account_subject(db, ALICE).await)
        .await
        .expect("pending")
        .expect("a live link");
    assert_eq!(pending.kind(), VerificationKind::Link);
    assert_eq!(pending.issue_id(), issued.issue_id());
    assert_eq!(pending.attempts_left(), 1);
    assert_eq!(pending.target(), Some(&target));

    clock.advance(5);
    let record = confirm_link(db, &store, &clock, &EMAIL_CHANGE, &secret)
        .await
        .expect("consumed");
    assert_eq!(record.purpose(), &EMAIL_CHANGE);
    assert_eq!(record.subject().account(), Some(ALICE));
    assert_eq!(record.target(), Some(&target));
    assert_eq!(record.issue_id(), issued.issue_id());
    assert_eq!(record.issued_at(), at(T0));
    assert_eq!(record.expires_at(), at(T0 + 600));
    assert!(
        confirm_link(db, &store, &clock, &EMAIL_CHANGE, &secret)
            .await
            .is_none(),
        "used once"
    );
    assert!(
        store
            .find_pending(&*clock, &EMAIL_CHANGE, record.subject())
            .await
            .expect("pending")
            .is_none()
    );
    database.cleanup().await;
}

/// A code is stored keyed and bound (never its digits or their plain SHA-256), and is accepted
/// once.
async fn codes_are_keyed_and_single_use(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let issued = issue_code(db, &store, &clock, ALICE, 5).await;
    let code = issued.code().to_owned();
    assert_eq!(code.len(), 6);
    assert_eq!(
        format!("{issued:?}"),
        format!(
            "IssuedCode {{ issue_id: {:?}, expires_at: {:?}, .. }}",
            issued.issue_id(),
            issued.expires_at()
        ),
        "Debug shows the fence and the expiry only"
    );
    let alice = account_subject(db, ALICE).await;
    let mut expected = Hmac::<Sha256>::new_from_slice(&KEY).expect("hmac");
    expected
        .update(format!("code\n{}\n{}\n{code}", EMAIL_CODE.as_str(), alice.as_str()).as_bytes());
    let expected = aster_forge_crypto::bytes_to_hex(&expected.finalize().into_bytes());
    assert_eq!(
        stored_hash(db, &alice, &EMAIL_CODE).await,
        expected,
        "the HMAC under the code key over purpose, subject and code"
    );
    assert_ne!(expected, aster_forge_crypto::sha256_hex(code.as_bytes()));
    for text in stored_text(db).await {
        assert_ne!(text, code, "the code is stored in clear");
    }
    let CodeVerdict::Accepted(record) = consume_code(db, &store, &clock, ALICE, &code).await else {
        panic!("the right code is accepted");
    };
    assert_eq!(record.issue_id(), issued.issue_id());
    assert_eq!(
        consume_code(db, &store, &clock, ALICE, &code).await,
        CodeVerdict::Rejected,
        "used once"
    );
    database.cleanup().await;
}

/// Issuing again supersedes at once: the old link and code stop verifying, a link found before
/// the re-issue consumes nothing, and a token of the other kind replaces either.
async fn issuing_again_supersedes(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);

    let first = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    let first_secret = first.secret().clone();
    let found_first = store
        .find_link(&*clock, &RESET, &first_secret)
        .await
        .expect("find")
        .expect("live");
    let second = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    assert_ne!(first.issue_id(), second.issue_id());
    assert!(
        store
            .find_link(&*clock, &RESET, &first_secret)
            .await
            .expect("find")
            .is_none(),
        "the old link stopped verifying"
    );
    // Found before the re-issue: the fence refuses it, and the new link is untouched.
    let fenced = as_account!(db, ALICE, |_subject, token| store.consume_link_in(
        &token,
        &*clock,
        found_first
    ))
    .expect("consume");
    assert!(fenced.is_none(), "a found link does not consume a re-issue");
    assert!(
        confirm_link(db, &store, &clock, &RESET, second.secret().expose())
            .await
            .is_some()
    );

    let first_code = issue_code(db, &store, &clock, ALICE, 5).await;
    let second_code = issue_code(db, &store, &clock, ALICE, 5).await;
    assert_ne!(
        second_code.code(),
        first_code.code(),
        "a new code never repeats the superseded one"
    );
    assert_eq!(
        consume_code(db, &store, &clock, ALICE, first_code.code()).await,
        CodeVerdict::Rejected,
        "the old code stopped verifying"
    );
    assert!(matches!(
        consume_code(db, &store, &clock, ALICE, second_code.code()).await,
        CodeVerdict::Accepted(_)
    ));

    // A link and a code of one purpose and subject replace each other.
    let link = as_account!(db, ALICE, |subject, token| store.issue_link_in(
        &token,
        &*clock,
        &EMAIL_CODE,
        &subject,
        None,
        ttl(600)
    ))
    .expect("link");
    let code = issue_code(db, &store, &clock, ALICE, 5).await;
    assert!(
        store
            .find_link(&*clock, &EMAIL_CODE, link.secret())
            .await
            .expect("find")
            .is_none(),
        "a code replaced the link"
    );
    as_account!(db, ALICE, |subject, token| store.issue_link_in(
        &token,
        &*clock,
        &EMAIL_CODE,
        &subject,
        None,
        ttl(600)
    ))
    .expect("link");
    assert_eq!(
        consume_code(db, &store, &clock, ALICE, code.code()).await,
        CodeVerdict::Rejected,
        "a link replaced the code"
    );
    database.cleanup().await;
}

/// After consumption, issuing again gives a working token.
async fn a_consumed_token_is_issued_again(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let first = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    assert!(
        confirm_link(db, &store, &clock, &RESET, first.secret().expose())
            .await
            .is_some()
    );
    clock.advance(1);
    let again = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    let record = confirm_link(db, &store, &clock, &RESET, again.secret().expose())
        .await
        .expect("the new link works");
    assert_eq!(record.issued_at(), at(T0 + 1));
    database.cleanup().await;
}

/// Tokens verify only for their purpose and subject; a refusal for another subject spends
/// nothing of the right subject's code.
async fn purpose_and_subject_bind_tokens(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let link = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    assert!(
        store
            .find_link(&*clock, &EMAIL_CHANGE, link.secret())
            .await
            .expect("find")
            .is_none(),
        "another purpose"
    );
    let code = issue_code(db, &store, &clock, ALICE, 1).await;
    assert_eq!(
        consume_code(db, &store, &clock, BOB, code.code()).await,
        CodeVerdict::Rejected,
        "another subject"
    );
    let other_purpose = as_account!(db, ALICE, |subject, token| store.consume_code_in(
        &token,
        &*clock,
        &RESET,
        &subject,
        code.code()
    ))
    .expect("consume");
    assert_eq!(other_purpose, CodeVerdict::Rejected, "another purpose");
    assert!(
        matches!(
            consume_code(db, &store, &clock, ALICE, code.code()).await,
            CodeVerdict::Accepted(_)
        ),
        "the single attempt was not spent by the other subject or purpose"
    );
    database.cleanup().await;
}

/// An account subject needs the transaction to hold that account: another account or none is
/// refused before anything is written. Flow subjects work without an account.
async fn account_subjects_need_their_account_held(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let alice = account_subject(db, ALICE).await;
    let error = as_account!(db, BOB, |_bob, token| store.issue_link_in(
        &token,
        &*clock,
        &RESET,
        &alice,
        None,
        ttl(600)
    ))
    .expect_err("Bob's transaction");
    assert!(
        matches!(error, VerificationStoreError::AccountNotHeld),
        "{error:?}"
    );
    let error = anonymous!(db, |token| store.issue_code_in(
        &token,
        &*clock,
        &EMAIL_CODE,
        &alice,
        None,
        policy(5)
    ))
    .expect_err("no account");
    assert!(matches!(error, VerificationStoreError::AccountNotHeld));
    assert_eq!(row_count(db).await, 0, "nothing written");

    let link = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    let found = store
        .find_link(&*clock, &RESET, link.secret())
        .await
        .expect("find")
        .expect("live");
    let error = anonymous!(db, |token| store.consume_link_in(&token, &*clock, found))
        .expect_err("no account");
    assert!(matches!(error, VerificationStoreError::AccountNotHeld));
    for refused in [
        anonymous!(db, |token| store.revoke_in(&token, &*clock, &RESET, &alice)).map(|_| ()),
        anonymous!(db, |token| store.revoke_subject_in(&token, &alice)).map(|_| ()),
        anonymous!(db, |token| store
            .consume_code_in(&token, &*clock, &RESET, &alice, "123456"))
        .map(|_| ()),
    ] {
        assert!(matches!(
            refused,
            Err(VerificationStoreError::AccountNotHeld)
        ));
    }
    assert!(
        confirm_link(db, &store, &clock, &RESET, link.secret().expose())
            .await
            .is_some(),
        "the refusals left the link live"
    );

    // An anonymous flow: issue and consume a code with no account.
    let flow = VerificationSubject::flow(&[9; 32]);
    let code = anonymous!(db, |token| store.issue_code_in(
        &token,
        &*clock,
        &EMAIL_CODE,
        &flow,
        None,
        policy(3)
    ))
    .expect("issue");
    let verdict = anonymous!(db, |token| store.consume_code_in(
        &token,
        &*clock,
        &EMAIL_CODE,
        &flow,
        code.code()
    ))
    .expect("consume");
    assert!(matches!(verdict, CodeVerdict::Accepted(_)));
    database.cleanup().await;
}

// --- Expiry and attempts ------------------------------------------------------------------------

/// `expires_at - 1` is live and `expires_at` is dead, for links and codes.
async fn tokens_expire_exactly_at_expires_at(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let link = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    clock.set(T0 + 599);
    let found = store
        .find_link(&*clock, &RESET, link.secret())
        .await
        .expect("find")
        .expect("live at expires_at - 1");
    clock.set(T0 + 600);
    assert!(
        store
            .find_link(&*clock, &RESET, link.secret())
            .await
            .expect("find")
            .is_none(),
        "dead at expires_at"
    );
    let late = as_account!(db, ALICE, |_subject, token| store
        .consume_link_in(&token, &*clock, found))
    .expect("consume");
    assert!(late.is_none(), "found in time, consumed too late");
    clock.set(T0);
    let link = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    clock.set(T0 + 599);
    assert!(
        confirm_link(db, &store, &clock, &RESET, link.secret().expose())
            .await
            .is_some()
    );

    clock.set(T0);
    let code = issue_code(db, &store, &clock, ALICE, 5).await;
    clock.set(T0 + 600);
    assert_eq!(
        consume_code(db, &store, &clock, ALICE, code.code()).await,
        CodeVerdict::Rejected
    );
    clock.set(T0);
    let code = issue_code(db, &store, &clock, ALICE, 5).await;
    clock.set(T0 + 599);
    assert!(matches!(
        consume_code(db, &store, &clock, ALICE, code.code()).await,
        CodeVerdict::Accepted(_)
    ));
    database.cleanup().await;
}

/// Readings carry microseconds (#219): a token issued at `t0 + 0.25 s` expires exactly 600 s
/// later, live one microsecond before and dead at it. The clock stepping back an hour after the
/// issue only keeps it live longer (until the clock reaches `expires_at` again), never panics.
async fn tokens_expire_at_the_microsecond_and_survive_a_backward_step(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    clock.advance_micros(250_000);
    let link = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    let expires_at = at(T0 + 600) + chrono::TimeDelta::microseconds(250_000);
    assert_eq!(link.expires_at(), expires_at);
    clock.advance(-3_600);
    assert!(
        store
            .find_link(&*clock, &RESET, link.secret())
            .await
            .expect("find")
            .is_some(),
        "an hour behind: still live"
    );
    clock.set(T0 + 600);
    clock.advance_micros(249_999);
    assert!(
        store
            .find_link(&*clock, &RESET, link.secret())
            .await
            .expect("find")
            .is_some(),
        "one microsecond before expires_at"
    );
    clock.advance_micros(1);
    assert!(
        store
            .find_link(&*clock, &RESET, link.secret())
            .await
            .expect("find")
            .is_none(),
        "dead exactly at expires_at"
    );
    database.cleanup().await;
}

/// A lifetime cap ends a token early; a cap not after the store's time is refused, and the
/// callback's error rolls the issue back.
async fn the_lifetime_cap_bounds_the_expiry(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let capped = as_account!(db, ALICE, |subject, token| store.issue_link_in(
        &token,
        &*clock,
        &RESET,
        &subject,
        None,
        ttl(600).not_after(at(T0 + 100))
    ))
    .expect("issue");
    assert_eq!(capped.expires_at(), at(T0 + 100));
    clock.set(T0 + 100);
    assert!(
        confirm_link(db, &store, &clock, &RESET, capped.secret().expose())
            .await
            .is_none()
    );
    let code = as_account!(db, ALICE, |subject, token| store.issue_code_in(
        &token,
        &*clock,
        &EMAIL_CODE,
        &subject,
        None,
        policy(5).not_after(at(T0 + 150))
    ))
    .expect("issue");
    assert_eq!(code.expires_at(), at(T0 + 150));

    let rows = row_count(db).await;
    let error = as_account!(db, BOB, |subject, token| store.issue_link_in(
        &token,
        &*clock,
        &RESET,
        &subject,
        None,
        ttl(600).not_after(at(T0 + 100))
    ))
    .expect_err("the cap passed");
    assert!(matches!(
        error,
        VerificationStoreError::InvalidEntry {
            field: VerificationField::NotAfter,
            problem: VerificationFieldProblem::NotInTheFuture
        }
    ));
    assert_eq!(
        row_count(db).await,
        rows,
        "the refused issue rolled back, placeholder row included"
    );
    database.cleanup().await;
}

/// `max - 1` misses then the right code is accepted; `max` misses exhaust it; a malformed code
/// spends one attempt; a rolled-back miss spends nothing.
async fn codes_count_attempts(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let alice = account_subject(db, ALICE).await;

    let code = issue_code(db, &store, &clock, ALICE, 3).await;
    for left in [2, 1] {
        assert_eq!(
            consume_code(db, &store, &clock, ALICE, &wrong(code.code())).await,
            CodeVerdict::Rejected
        );
        assert_eq!(attempts_left(&store, &clock, &alice).await, Some(left));
    }
    assert!(matches!(
        consume_code(db, &store, &clock, ALICE, code.code()).await,
        CodeVerdict::Accepted(_)
    ));

    let code = issue_code(db, &store, &clock, ALICE, 3).await;
    for _ in 0..3 {
        assert_eq!(
            consume_code(db, &store, &clock, ALICE, &wrong(code.code())).await,
            CodeVerdict::Rejected
        );
    }
    assert_eq!(
        attempts_left(&store, &clock, &alice).await,
        None,
        "exhausted"
    );
    assert_eq!(
        consume_code(db, &store, &clock, ALICE, code.code()).await,
        CodeVerdict::Rejected,
        "the right code after max misses"
    );

    let code = issue_code(db, &store, &clock, ALICE, 2).await;
    for malformed in ["12345", "abcdef"] {
        assert_eq!(
            consume_code(db, &store, &clock, ALICE, malformed).await,
            CodeVerdict::Rejected
        );
    }
    assert_eq!(
        consume_code(db, &store, &clock, ALICE, code.code()).await,
        CodeVerdict::Rejected,
        "two malformed inputs spent both attempts"
    );

    let code = issue_code(db, &store, &clock, ALICE, 1).await;
    let rolled_back = with_auth_transaction(db, async |auth| {
        let held = auth.account_locked(ALICE);
        let subject = VerificationSubject::account_of(&held)?;
        let token = held.advance::<Token>();
        let verdict = store
            .consume_code_in(&token, &*clock, &EMAIL_CODE, &subject, &wrong(code.code()))
            .await?;
        assert_eq!(verdict, CodeVerdict::Rejected);
        Err::<(), _>(VerificationStoreError::Clock)
    })
    .await;
    assert!(rolled_back.is_err());
    assert_eq!(
        attempts_left(&store, &clock, &alice).await,
        Some(1),
        "the rollback restored it"
    );
    assert!(matches!(
        consume_code(db, &store, &clock, ALICE, code.code()).await,
        CodeVerdict::Accepted(_)
    ));
    database.cleanup().await;
}

// --- Concurrency --------------------------------------------------------------------------------

/// One racing consumer, on its own connection: a link (from its own find) or a code.
async fn race_consume(
    db: DatabaseConnection,
    store: VerificationTokenStore,
    clock: Arc<ManualClock>,
    secret: Option<LinkSecret>,
    code: String,
) -> Outcome<bool> {
    let found = match &secret {
        Some(secret) => store.find_link(&*clock, &RESET, secret).await?,
        None => None,
    };
    let won = with_auth_transaction(&db, async |auth| {
        let held = auth.account_locked(ALICE);
        let subject = VerificationSubject::account_of(&held)?;
        let token = held.advance::<Token>();
        match found {
            Some(found) => Ok(store
                .consume_link_in(&token, &*clock, found)
                .await?
                .is_some()),
            None if secret.is_some() => Ok(false),
            None => Ok(matches!(
                store
                    .consume_code_in(&token, &*clock, &EMAIL_CODE, &subject, &code)
                    .await?,
                CodeVerdict::Accepted(_)
            )),
        }
    })
    .await;
    db.close().await.expect("close");
    won
}

/// Eight consumers of one link, then of one code, each on its own connection after a barrier:
/// exactly one wins, and no contender fails (on `SQLite` they wait for the write lock).
async fn concurrent_consumers_have_one_winner(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let link = issue_link(&database.db, &store, &clock, ALICE, &RESET, None).await;
    let code = issue_code(&database.db, &store, &clock, ALICE, 20).await;
    for secret in [Some(link.secret().clone()), None] {
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let tasks: Vec<_> = database
            .independent_connections(8)
            .await
            .into_iter()
            .map(|db| {
                let (store, clock, barrier, secret, code) = (
                    store.clone(),
                    clock.clone(),
                    barrier.clone(),
                    secret.clone(),
                    code.code().to_owned(),
                );
                tokio::spawn(async move {
                    barrier.wait().await;
                    race_consume(db, store, clock, secret, code).await
                })
            })
            .collect();
        let mut winners = 0;
        for task in tasks {
            if task.await.expect("task").expect("no contender fails") {
                winners += 1;
            }
        }
        assert_eq!(winners, 1, "exactly one winner");
    }
    database.cleanup().await;
}

/// Eight issues for one purpose and subject, concurrently on their own connections (the row
/// does not exist yet): all complete, with no deadlock, and exactly one link is live.
async fn concurrent_issues_all_complete(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = database
        .independent_connections(8)
        .await
        .into_iter()
        .map(|db| {
            let (store, clock, barrier) = (store.clone(), clock.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                let issued = as_account!(&db, ALICE, |subject, token| store.issue_link_in(
                    &token,
                    &*clock,
                    &RESET,
                    &subject,
                    None,
                    ttl(600)
                ));
                db.close().await.expect("close");
                issued
            })
        })
        .collect();
    let mut issued = Vec::new();
    for task in tasks {
        issued.push(task.await.expect("task").expect("every issue completes"));
    }
    let mut live = 0;
    for link in &issued {
        if store
            .find_link(&*clock, &RESET, link.secret())
            .await
            .expect("find")
            .is_some()
        {
            live += 1;
        }
    }
    assert_eq!(live, 1, "the last issue superseded the others");
    assert_eq!(row_count(&database.db).await, 1);
    database.cleanup().await;
}

/// The issue in `db`'s own transaction, holding ALICE, reading `clock`.
async fn issue_task(
    db: DatabaseConnection,
    store: VerificationTokenStore,
    clock: Arc<dyn Clock>,
) -> Outcome<IssuedLink> {
    let issued = as_account!(&db, ALICE, |subject, token| store.issue_link_in(
        &token,
        &*clock,
        &RESET,
        &subject,
        None,
        ttl(600)
    ));
    db.close().await.expect("close");
    issued
}

/// Returns once `task` waits for a row lock, seen in the backend's lock-wait view; panics if it
/// finishes instead or never waits. `SQLite` serializes write transactions on its database lock
/// (structurally: they begin `IMMEDIATE`), so it has no row-lock wait to observe and returns at
/// once: the interleaving's outcome there is the same whenever the contender runs. Without the
/// container backends only `SQLite` runs, so the callers skip it.
#[cfg(feature = "database-container-tests")]
async fn wait_for_lock(database: &TestDatabase, task: &impl Fn() -> bool) {
    if database.backend() == DatabaseBackend::Sqlite {
        return;
    }
    for _ in 0..3_000 {
        if database.lock_waiters().await > 0 {
            return;
        }
        assert!(
            !task(),
            "the contender finished without waiting for the lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the contender never waited for the row lock");
}

/// D1 (`PostgreSQL` and `MySQL`): an issue that waited for the row lock records the time after
/// the wait. Another transaction holds the row `FOR UPDATE`; the issue waits for it, seen in the
/// lock-wait view. The clock reads `T0` while the lock is held and `T0 + 7` once it is released
/// (`LockAwareClock`), so the stored times show which side of the lock it was read on, and a read
/// while held is counted. `SQLite` has no row lock to wait on: its write transactions begin
/// `IMMEDIATE`, so a transaction takes the database lock before any read and the clock read after
/// the store's first statement is structurally after every other writer.
#[cfg(feature = "database-container-tests")]
async fn the_clock_is_read_after_the_lock(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    issue_link(
        &database.db,
        &store,
        &ManualClock::at(T0),
        ALICE,
        &RESET,
        None,
    )
    .await;
    let mut connections = database.independent_connections(2).await;
    let waiter = connections.pop().expect("waiter");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_unprepared(&format!(
            "SELECT subject FROM {TABLE} WHERE subject = '{}' AND purpose = '{}' FOR UPDATE",
            account_subject(&database.db, ALICE).await.as_str(),
            RESET.as_str()
        ))
        .await
        .expect("lock the row");
    let clock = Arc::new(LockAwareClock::new(T0, T0 + 7));
    let issue = tokio::spawn(issue_task(waiter, store.clone(), clock.clone()));
    // Until the issue waits for the lock, or reads the clock while it is held (reported below);
    // never either is a failure, before the lock is released.
    let mut observed = false;
    for _ in 0..3_000 {
        if clock.reads_while_held() > 0 || database.lock_waiters().await > 0 {
            observed = true;
            break;
        }
        assert!(
            !issue.is_finished(),
            "the issue finished without waiting for the lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(observed, "the issue never waited for the row lock");
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let issued = issue.await.expect("task").expect("issued");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "the clock is not read while the lock is held"
    );
    assert_eq!(
        issued.expires_at(),
        at(T0 + 7 + 600),
        "the clock is read after the lock wait"
    );
    let record = confirm_link(
        &database.db,
        &store,
        &ManualClock::at(T0 + 7),
        &RESET,
        issued.secret().expose(),
    )
    .await
    .expect("the issue is live");
    assert_eq!(record.issued_at(), at(T0 + 7));
    holder.close().await.expect("close");
    database.cleanup().await;
}

/// A consumer holding the row (paused after its lock, before deciding) keeps a re-issue waiting:
/// it consumes the issue it found, with that issue's target, and the re-issue that follows is
/// live with its own target. Without the lock the re-issue would commit meanwhile and the
/// consumer's write would spend the new token.
async fn a_consumer_holds_the_row_against_a_re_issue(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let old = VerificationTarget::new("old@example.com").expect("target");
    let new = VerificationTarget::new("new@example.com").expect("target");
    let first = issue_link(
        &database.db,
        &store,
        &clock,
        ALICE,
        &EMAIL_CHANGE,
        Some(&old),
    )
    .await;
    let found = store
        .find_link(&*clock, &EMAIL_CHANGE, first.secret())
        .await
        .expect("find")
        .expect("live");
    let mut connections = database.independent_connections(2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_tokens.locked").expect("arm");

    let consumer_db = connections.remove(0);
    let (consumer_store, consumer_clock) = (store.clone(), clock.clone());
    let consumer = scenario.spawn("consumer", async move {
        let record = as_account!(&consumer_db, ALICE, |_subject, token| consumer_store
            .consume_link_in(&token, &*consumer_clock, found));
        consumer_db.close().await.expect("close");
        record
    });
    let consumer_holds = locked.reached().await.expect("the consumer holds the row");

    locked.pass(1);
    let issuer_db = connections.remove(0);
    let (issuer_store, issuer_clock, issuer_target) = (store.clone(), clock.clone(), new.clone());
    let issuer = scenario.spawn("issuer", async move {
        let issued = as_account!(&issuer_db, ALICE, |subject, token| issuer_store
            .issue_link_in(
                &token,
                &*issuer_clock,
                &EMAIL_CHANGE,
                &subject,
                Some(&issuer_target),
                ttl(600)
            ));
        issuer_db.close().await.expect("close");
        issued
    });
    // The re-issue waits for the consumer's lock.
    #[cfg(feature = "database-container-tests")]
    wait_for_lock(&database, &|| issuer.is_finished()).await;
    consumer_holds.release();
    let record = consumer
        .join()
        .await
        .expect("consumer")
        .expect("consume")
        .expect("the consumer consumed the issue it found");
    assert_eq!(record.target(), Some(&old));
    assert_eq!(record.issue_id(), first.issue_id());
    let second = issuer.join().await.expect("issuer").expect("re-issued");
    let record = confirm_link(
        &database.db,
        &store,
        &clock,
        &EMAIL_CHANGE,
        second.secret().expose(),
    )
    .await
    .expect("the re-issue is live");
    assert_eq!(record.target(), Some(&new));
    database.cleanup().await;
}

/// A re-issue that holds the row (paused after its lock) keeps a consumer of the earlier issue
/// waiting; once it commits, the consumer finds the fence moved and consumes nothing, and the
/// re-issued link stays live.
async fn a_re_issue_fences_a_waiting_consumer(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    let first = issue_link(&database.db, &store, &clock, ALICE, &RESET, None).await;
    let found = store
        .find_link(&*clock, &RESET, first.secret())
        .await
        .expect("find")
        .expect("live");
    let mut connections = database.independent_connections(2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("verification_tokens.locked").expect("arm");

    let issuer = scenario.spawn(
        "issuer",
        issue_task(
            connections.remove(0),
            store.clone(),
            clock.clone() as Arc<dyn Clock>,
        ),
    );
    let issuer_holds = locked.reached().await.expect("the issuer holds the row");
    locked.pass(1);
    let consumer_db = connections.remove(0);
    let (consumer_store, consumer_clock) = (store.clone(), clock.clone());
    let consumer = scenario.spawn("consumer", async move {
        let record = as_account!(&consumer_db, ALICE, |_subject, token| consumer_store
            .consume_link_in(&token, &*consumer_clock, found));
        consumer_db.close().await.expect("close");
        record
    });
    // The consumer waits for the issuer's lock.
    #[cfg(feature = "database-container-tests")]
    wait_for_lock(&database, &|| consumer.is_finished()).await;
    issuer_holds.release();
    let second = issuer.join().await.expect("issuer").expect("re-issued");
    assert!(
        consumer
            .join()
            .await
            .expect("consumer")
            .expect("consume")
            .is_none(),
        "the fence refused the superseded issue"
    );
    assert!(
        confirm_link(
            &database.db,
            &store,
            &clock,
            &RESET,
            second.secret().expose()
        )
        .await
        .is_some(),
        "the re-issue was not spent"
    );
    database.cleanup().await;
}

// --- Cleanup ------------------------------------------------------------------------------------

/// `revoke_in` removes one purpose's token and says whether it was live; `revoke_subject_in`
/// removes every token of a subject and no other.
async fn revocation_removes_tokens(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    let reset = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    issue_link(db, &store, &clock, ALICE, &EMAIL_CHANGE, None).await;
    issue_code(db, &store, &clock, ALICE, 5).await;
    let bob = issue_link(db, &store, &clock, BOB, &RESET, None).await;

    let revoked = as_account!(db, ALICE, |subject, token| store
        .revoke_in(&token, &*clock, &RESET, &subject))
    .expect("revoke");
    assert!(revoked, "a live token was revoked");
    assert!(
        store
            .find_link(&*clock, &RESET, reset.secret())
            .await
            .expect("find")
            .is_none()
    );
    let again = as_account!(db, ALICE, |subject, token| store
        .revoke_in(&token, &*clock, &RESET, &subject))
    .expect("revoke");
    assert!(!again, "nothing left to revoke");
    assert!(
        confirm_link(db, &store, &clock, &RESET, bob.secret().expose())
            .await
            .is_some()
    );
    let spent = as_account!(db, BOB, |subject, token| store
        .revoke_in(&token, &*clock, &RESET, &subject))
    .expect("revoke");
    assert!(!spent, "a consumed token is not live");

    let removed = as_account!(db, ALICE, |subject, token| store
        .revoke_subject_in(&token, &subject))
    .expect("revoke subject");
    assert_eq!(removed, 2, "the email change link and the code");
    assert_eq!(
        row_count(db).await,
        0,
        "Bob's consumed row went with revoke_in"
    );
    issue_link(db, &store, &clock, BOB, &RESET, None).await;
    let removed = as_account!(db, ALICE, |subject, token| store
        .revoke_subject_in(&token, &subject))
    .expect("revoke subject");
    assert_eq!(removed, 0);
    assert_eq!(row_count(db).await, 1, "Bob's token stays");
    database.cleanup().await;
}

/// `delete_expired` deletes at most `limit` expired rows, oldest first, across its batches of
/// 256, and never a live one.
async fn delete_expired_honours_the_limit(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let clock = ManualClock::at(T0);
    // 260 expired tokens (one per flow subject, issued a second apart) and one live one.
    let flow_of = |index: u16| {
        let mut digest = [0_u8; 32];
        digest[..2].copy_from_slice(&index.to_be_bytes());
        VerificationSubject::flow(&digest)
    };
    for index in 0..260 {
        let flow = flow_of(index);
        anonymous!(db, |token| store.issue_link_in(
            &token,
            &*clock,
            &RESET,
            &flow,
            None,
            ttl(10)
        ))
        .expect("issue");
        clock.advance(1);
    }
    let live = issue_link(db, &store, &clock, ALICE, &RESET, None).await;
    clock.set(T0 + 260 + 9);
    let limit = |n| NonZeroU32::new(n).expect("limit");
    assert_eq!(
        store
            .delete_expired(&*clock, limit(2))
            .await
            .expect("delete"),
        2
    );
    // The two oldest went: the third flow's token is the oldest left.
    let oldest_left = flow_of(2);
    let pending = db
        .query_one_raw(Statement::from_string(
            database.backend(),
            format!(
                "SELECT subject FROM {TABLE} WHERE subject <> '{}' ORDER BY expires_at LIMIT 1",
                account_subject(db, ALICE).await.as_str()
            ),
        ))
        .await
        .expect("oldest")
        .expect("row")
        .try_get_by_index::<String>(0)
        .expect("subject");
    assert_eq!(pending, oldest_left.as_str());
    assert_eq!(
        store
            .delete_expired(&*clock, limit(257))
            .await
            .expect("delete"),
        257,
        "more than one batch"
    );
    assert_eq!(
        store
            .delete_expired(&*clock, limit(1000))
            .await
            .expect("delete"),
        1,
        "the last expired row; the live one stays"
    );
    assert_eq!(row_count(db).await, 1);
    assert!(
        store
            .find_link(&*clock, &RESET, live.secret())
            .await
            .expect("find")
            .is_some()
    );
    database.cleanup().await;
}

/// A token re-issued between `delete_expired`'s select and its delete survives, even when the
/// re-issuing instance's clock lags the deleter's by more than the lifetime (so the new expiry is
/// also past by the deleter's clock): the delete matches the issue it selected, not the time.
async fn delete_expired_spares_a_re_issue_from_a_lagging_clock(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let db = &database.db;
    let flow = VerificationSubject::flow(&[0x5e; 32]);
    let issue_at = |seconds: i64| {
        let (store, flow) = (store.clone(), flow.clone());
        async move {
            anonymous!(db, |token| store.issue_link_in(
                &token,
                &*ManualClock::at(seconds),
                &RESET,
                &flow,
                None,
                ttl(10)
            ))
            .expect("issue")
        }
    };
    issue_at(T0).await;
    let scenario = Scenario::new();
    let selected = scenario
        .arm("verification_cleanup.expired_selected")
        .expect("arm");
    let deleter_store = store.clone();
    let deleter = scenario.spawn("deleter", async move {
        deleter_store
            .delete_expired(&*ManualClock::at(T0 + 20), NonZeroU32::MIN)
            .await
    });
    let paused = selected
        .reached()
        .await
        .expect("the deleter selected the expired token");
    // Another instance, its clock 15 s behind: the new link expires at T0 + 15, before the
    // deleter's T0 + 20, but it is live where it was issued.
    let reissued = issue_at(T0 + 5).await;
    paused.release();
    assert_eq!(
        deleter.join().await.expect("deleter").expect("delete"),
        0,
        "the selected issue was superseded"
    );
    assert!(
        store
            .find_link(&*ManualClock::at(T0 + 5), &RESET, reissued.secret())
            .await
            .expect("find")
            .is_some(),
        "the re-issued link survives"
    );
    database.cleanup().await;
}

/// D6: with the table dropped at runtime, a database error's `Display` has no driver text and its
/// `source()` is the classified `DbError`.
async fn database_errors_hide_driver_text(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = ready_store(&database).await;
    let clock = ManualClock::at(T0);
    database
        .db
        .execute_unprepared(&format!("DROP TABLE {TABLE}"))
        .await
        .expect("drop");
    let secret = LinkSecret::parse(&"A".repeat(43)).expect("secret");
    let error = store
        .find_link(&*clock, &RESET, &secret)
        .await
        .expect_err("no table");
    assert_eq!(
        error.to_string(),
        "the verification token database operation failed"
    );
    let source = std::error::Error::source(&error).expect("source");
    assert!(source.downcast_ref::<aster_forge_db::DbError>().is_some());
    database.cleanup().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_set_makes_the_store_ready(backend).await;
    links_are_single_use_and_never_stored(backend).await;
    codes_are_keyed_and_single_use(backend).await;
    issuing_again_supersedes(backend).await;
    a_consumed_token_is_issued_again(backend).await;
    purpose_and_subject_bind_tokens(backend).await;
    account_subjects_need_their_account_held(backend).await;
    tokens_expire_exactly_at_expires_at(backend).await;
    tokens_expire_at_the_microsecond_and_survive_a_backward_step(backend).await;
    the_lifetime_cap_bounds_the_expiry(backend).await;
    codes_count_attempts(backend).await;
    concurrent_consumers_have_one_winner(backend).await;
    concurrent_issues_all_complete(backend).await;
    // D1, the clock read after the lock wait, runs on PostgreSQL and MySQL only (see
    // `the_clock_is_read_after_the_lock`): on SQLite the order is structural.
    a_consumer_holds_the_row_against_a_re_issue(backend).await;
    a_re_issue_fences_a_waiting_consumer(backend).await;
    revocation_removes_tokens(backend).await;
    delete_expired_honours_the_limit(backend).await;
    delete_expired_spares_a_re_issue_from_a_lagging_clock(backend).await;
    database_errors_hide_driver_text(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_verification() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_verification() {
    contract(Backend::Postgres).await;
    the_clock_is_read_after_the_lock(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_verification() {
    contract(Backend::MySql).await;
    the_clock_is_read_after_the_lock(Backend::MySql).await;
}

// --- Schema snapshots ---------------------------------------------------------------------------

/// The release schema snapshots of every auth table (`schema/<backend>/aster_forge_auth_*.sql`,
/// #169): they match what the crate's migration sets create, and released entries never change.
/// The check takes all of the crate's sets at once (a snapshot without its table is a removed
/// table), so it needs `mfa` too. Regenerate with `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
#[cfg(feature = "mfa")]
async fn schema_snapshot(backend: Backend) {
    let current = TestDatabase::new(backend).await;
    let released = TestDatabase::new(backend).await;
    aster_forge_db_migration::test_support::assert_schema_snapshot(
        &current.db,
        &released.db,
        [
            aster_forge_auth::mfa::migrations(),
            aster_forge_auth::verification::migrations(),
        ],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current.cleanup().await;
    released.cleanup().await;
}

#[cfg(feature = "mfa")]
#[tokio::test]
async fn sqlite_schema_snapshot() {
    schema_snapshot(Backend::Sqlite).await;
}

#[cfg(all(feature = "mfa", feature = "database-container-tests"))]
#[tokio::test]
async fn postgres_schema_snapshot() {
    schema_snapshot(Backend::Postgres).await;
}

#[cfg(all(feature = "mfa", feature = "database-container-tests"))]
#[tokio::test]
async fn mysql_schema_snapshot() {
    schema_snapshot(Backend::MySql).await;
}
