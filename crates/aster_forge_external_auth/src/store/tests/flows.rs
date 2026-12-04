//! The login and pending flow tables on every backend: single consumption, browser binding,
//! exact expiry, the clock read after the lock, offers and their fail-closed decoding, rollback,
//! bounded expiry cleanup and refused values.

use std::num::NonZeroU32;
use std::sync::Arc;

use aster_forge_auth::stage::Flow;
use aster_forge_auth::{AccountId, Clock, with_auth_transaction};
use chrono::DateTime;
use sea_orm::{ConnectionTrait as _, DatabaseConnection};

use super::super::flows::{
    BrowserBinding, ExternalAuthFlowStore, FlowHash, FlowLifetime, LinkOffer, LoginFlow,
    NewLoginFlow, PendingFlow, PendingIdentity, StateHash,
};
use crate::test_database::{Backend, LockAwareClock, ManualClock, TestDatabase, stores};
use crate::{
    ExternalAuthField, ExternalAuthFieldProblem, ExternalAuthStoreError, IdentityNamespace,
    IdentitySubject, ProviderId,
};

const LOGIN_TABLE: &str = "aster_forge_external_auth_login_flows";
const PENDING_TABLE: &str = "aster_forge_external_auth_pending_flows";
/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;
const LOGIN_TTL: u32 = 300;
const PENDING_TTL: u32 = 1800;
const GITHUB: ProviderId = ProviderId::new(1);
const ALICE: AccountId = AccountId::new(7);

type Outcome<T> = Result<T, ExternalAuthStoreError>;

fn at(seconds: i64) -> chrono::DateTime<chrono::Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

fn ttl(seconds: u32) -> FlowLifetime {
    FlowLifetime::from_secs(seconds).expect("lifetime")
}

fn browser() -> BrowserBinding {
    BrowserBinding::of("browser-secret-of-the-starting-tab")
}

fn other_browser() -> BrowserBinding {
    BrowserBinding::of("a-mail-scanner-or-another-browser")
}

fn new_login<'a>(state: &'a StateHash, binding: &'a BrowserBinding) -> NewLoginFlow<'a> {
    NewLoginFlow {
        state,
        binding,
        provider: GITHUB,
        nonce: Some("nonce-1"),
        pkce_verifier: Some("verifier-1"),
        redirect_uri: "https://drive.example.com/api/auth/external/callback",
        return_path: "/files",
    }
}

async fn start(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    flow: NewLoginFlow<'_>,
) -> Outcome<chrono::DateTime<chrono::Utc>> {
    with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .insert_login_in(&flow_stage, clock, flow, ttl(LOGIN_TTL))
            .await
    })
    .await
}

async fn consume_login(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    state: &StateHash,
    binding: &BrowserBinding,
) -> Outcome<Option<LoginFlow>> {
    with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .consume_login_in(&flow_stage, clock, state, binding)
            .await
    })
    .await
}

/// A login flow started and consumed at `T0`, and a pending flow created from it.
async fn pending_flow(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    token: &str,
) -> (FlowHash, PendingFlow) {
    let state = StateHash::of(&format!("state-for-{token}"));
    let binding = browser();
    start(db, store, clock, new_login(&state, &binding))
        .await
        .expect("start");
    let origin = consume_login(db, store, clock, &state, &binding)
        .await
        .expect("consume")
        .expect("live");
    let flow = FlowHash::of(token);
    let (namespace, subject) = (
        IdentityNamespace::new("https://github.com").expect("namespace"),
        IdentitySubject::new("12345").expect("subject"),
    );
    let pending: Outcome<PendingFlow> = with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .insert_pending_in(
                &flow_stage,
                clock,
                &origin,
                &flow,
                PendingIdentity {
                    namespace: &namespace,
                    subject: &subject,
                    provider_email: Some("alice@example.com"),
                    display_name: Some("Alice"),
                    preferred_username: Some("alice"),
                },
                ttl(PENDING_TTL),
            )
            .await
    })
    .await;
    (flow, pending.expect("pending flow"))
}

async fn lock_pending(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    flow: &FlowHash,
    binding: &BrowserBinding,
) -> Option<PendingFlow> {
    let locked: Outcome<Option<PendingFlow>> = with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .lock_pending_in(&flow_stage, clock, flow, binding)
            .await
    })
    .await;
    locked.expect("lock")
}

async fn offer(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    flow: &FlowHash,
    binding: &BrowserBinding,
    offer: LinkOffer,
) -> Outcome<Option<PendingFlow>> {
    with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .offer_in(&flow_stage, clock, flow, binding, offer)
            .await
    })
    .await
}

async fn consume_pending(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    flow: &FlowHash,
    binding: &BrowserBinding,
) -> Outcome<Option<PendingFlow>> {
    with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .consume_pending_in(&flow_stage, clock, flow, binding)
            .await
    })
    .await
}

async fn count(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(sea_orm::Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index(0)
    .expect("count")
}

// --- Login flows ---------------------------------------------------------------------------------

/// A login flow is consumed once, by its own browser, until it expires at `expires_at` exactly.
/// Another browser's callback consumes nothing, so it cannot burn the flow.
async fn login_flows_are_bound_and_single_use(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = ManualClock::at(T0);
    let (state, binding) = (StateHash::of("state-1"), browser());
    let expires_at = start(db, &store, &*clock, new_login(&state, &binding))
        .await
        .expect("start");
    assert_eq!(expires_at, at(T0 + i64::from(LOGIN_TTL)));
    assert_eq!(
        consume_login(db, &store, &*clock, &state, &other_browser())
            .await
            .expect("other browser"),
        None
    );
    assert_eq!(
        consume_login(db, &store, &*clock, &StateHash::of("state-2"), &binding)
            .await
            .expect("unknown"),
        None
    );
    clock.set(T0 + i64::from(LOGIN_TTL) - 1);
    let consumed = consume_login(db, &store, &*clock, &state, &binding)
        .await
        .expect("consume")
        .expect("live one second before expiry");
    assert_eq!(
        consumed,
        LoginFlow {
            binding: binding.clone(),
            provider: GITHUB,
            nonce: Some("nonce-1".to_owned()),
            pkce_verifier: Some("verifier-1".to_owned()),
            redirect_uri: "https://drive.example.com/api/auth/external/callback".to_owned(),
            return_path: "/files".to_owned(),
            created_at: at(T0),
            expires_at,
        }
    );
    assert_eq!(consumed.nonce.as_deref(), Some("nonce-1"));
    assert_eq!(consumed.pkce_verifier.as_deref(), Some("verifier-1"));
    assert_eq!(consumed.return_path, "/files");
    assert_eq!(
        consume_login(db, &store, &*clock, &state, &binding)
            .await
            .expect("again"),
        None,
        "single use"
    );

    let (late, late_binding) = (StateHash::of("state-3"), browser());
    clock.set(T0);
    start(db, &store, &*clock, new_login(&late, &late_binding))
        .await
        .expect("start");
    clock.set(T0 + i64::from(LOGIN_TTL));
    assert_eq!(
        consume_login(db, &store, &*clock, &late, &late_binding)
            .await
            .expect("expired"),
        None,
        "dead at expires_at"
    );
    database.cleanup().await;
}

/// Eight callbacks of one flow at once: exactly one gets it.
async fn concurrent_callbacks_have_one_winner(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let (_, store) = stores(&database.db).await;
    let clock = ManualClock::at(T0);
    let (state, binding) = (StateHash::of("raced"), browser());
    start(&database.db, &store, &*clock, new_login(&state, &binding))
        .await
        .expect("start");
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = database
        .racing_connections(8)
        .await
        .into_iter()
        .map(|db| {
            let (store, clock, barrier, state, binding) = (
                store.clone(),
                clock.clone(),
                barrier.clone(),
                state.clone(),
                binding.clone(),
            );
            tokio::spawn(async move {
                barrier.wait().await;
                consume_login(&db, &store, &*clock, &state, &binding).await
            })
        })
        .collect();
    let mut winners = 0;
    for task in tasks {
        if task
            .await
            .expect("task")
            .expect("no contender fails")
            .is_some()
        {
            winners += 1;
        }
    }
    assert_eq!(winners, 1);
    database.cleanup().await;
}

/// D1 (`PostgreSQL` and `MySQL`): a callback that waited for the flow's row lock judges expiry
/// by the time after the wait. The clock reads one second before expiry while another
/// transaction holds the row and the expiry itself after; the waiting callback gets nothing.
async fn a_callback_reads_the_clock_after_the_lock(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let (_, store) = stores(&database.db).await;
    let (state, binding) = (StateHash::of("waited"), browser());
    start(
        &database.db,
        &store,
        &*ManualClock::at(T0),
        new_login(&state, &binding),
    )
    .await
    .expect("start");
    let mut connections = database.racing_connections(2).await;
    let (waiter, holder) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_unprepared(&format!(
            "SELECT state_hash FROM {LOGIN_TABLE} WHERE state_hash = '{}' FOR UPDATE",
            state.as_str()
        ))
        .await
        .expect("hold the row");
    let expires = T0 + i64::from(LOGIN_TTL);
    let clock = LockAwareClock::new(expires - 1, expires);
    let consuming = tokio::spawn({
        let (store, clock, state, binding) =
            (store.clone(), clock.clone(), state.clone(), binding.clone());
        async move { consume_login(&waiter, &store, &*clock, &state, &binding).await }
    });
    database
        .wait_for_lock_waiter(|| consuming.is_finished())
        .await;
    clock.release();
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    assert_eq!(consuming.await.expect("task").expect("consume"), None);
    assert_eq!(clock.reads_while_held(), 0, "no clock read before the lock");
    database.cleanup().await;
}

/// A consumption whose callback fails afterwards rolls back: the flow stays consumable.
async fn a_consumption_rolls_back_with_the_transaction(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = ManualClock::at(T0);
    let (state, binding) = (StateHash::of("rolled"), browser());
    start(db, &store, &*clock, new_login(&state, &binding))
        .await
        .expect("start");
    let result: Outcome<()> = with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        let consumed = store
            .consume_login_in(&flow_stage, &*clock, &state, &binding)
            .await?;
        assert!(consumed.is_some());
        Err(ExternalAuthStoreError::Clock)
    })
    .await;
    assert!(result.is_err());
    assert!(
        consume_login(db, &store, &*clock, &state, &binding)
            .await
            .expect("consume")
            .is_some()
    );
    database.cleanup().await;
}

// --- Pending flows -------------------------------------------------------------------------------

/// A pending flow copies the login flow's provider, browser binding and return path; it is locked
/// and consumed only by that browser; an offer is recorded and replaced while it is live, and an
/// offer or consumption after the consumption finds it closed.
async fn pending_flows_follow_their_browser(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = ManualClock::at(T0);
    let (flow, created) = pending_flow(db, &store, &*clock, "pending-1").await;
    assert_eq!(created.binding, browser());
    assert_eq!(created.provider, GITHUB);
    assert_eq!(created.return_path, "/files");
    assert_eq!(created.offer, None);
    assert_eq!(created.expires_at, at(T0 + i64::from(PENDING_TTL)));
    assert_eq!(
        lock_pending(db, &store, &*clock, &flow, &browser()).await,
        Some(created.clone())
    );
    assert_eq!(
        lock_pending(db, &store, &*clock, &flow, &other_browser()).await,
        None
    );
    let password = LinkOffer::Password { account: ALICE };
    assert_eq!(
        offer(
            db,
            &store,
            &*clock,
            &flow,
            &other_browser(),
            password.clone()
        )
        .await
        .expect("other browser"),
        None,
        "another browser's offer finds the flow closed"
    );
    let offered = offer(db, &store, &*clock, &flow, &browser(), password)
        .await
        .expect("offer")
        .expect("a live flow takes an offer");
    assert_eq!(offered.offer, Some(LinkOffer::Password { account: ALICE }));
    let confirmed = LinkOffer::ConfirmedEmail {
        account: AccountId::new(8),
        email: "owner@example.com".to_owned(),
    };
    assert!(
        offer(db, &store, &*clock, &flow, &browser(), confirmed.clone())
            .await
            .expect("replace")
            .is_some()
    );
    assert_eq!(
        consume_pending(db, &store, &*clock, &flow, &other_browser())
            .await
            .expect("other browser"),
        None,
        "another browser consumes nothing"
    );
    let consumed = consume_pending(db, &store, &*clock, &flow, &browser())
        .await
        .expect("consume")
        .expect("live");
    assert_eq!(consumed.offer, Some(confirmed));
    assert_eq!(consumed.namespace.as_str(), "https://github.com");
    assert_eq!(
        consumed.provider_email.as_deref(),
        Some("alice@example.com")
    );
    assert_eq!(
        consume_pending(db, &store, &*clock, &flow, &browser())
            .await
            .expect("again"),
        None
    );
    assert_eq!(
        offer(
            db,
            &store,
            &*clock,
            &flow,
            &browser(),
            LinkOffer::Password { account: ALICE }
        )
        .await
        .expect("closed"),
        None,
        "an offer after the consumption finds the flow closed"
    );
    database.cleanup().await;
}

/// A pending flow is live until one second before `expires_at` and dead at it; eight concurrent
/// consumptions of a live one have exactly one winner.
async fn pending_flows_expire_and_are_consumed_once(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let (_, store) = stores(&database.db).await;
    let clock = ManualClock::at(T0);
    let (expiring, _) = pending_flow(&database.db, &store, &*clock, "expiring").await;
    let (raced, _) = pending_flow(&database.db, &store, &*clock, "raced").await;
    let expires = T0 + i64::from(PENDING_TTL);
    clock.set(expires - 1);
    assert!(
        lock_pending(&database.db, &store, &*clock, &expiring, &browser())
            .await
            .is_some()
    );
    clock.set(expires);
    assert_eq!(
        consume_pending(&database.db, &store, &*clock, &expiring, &browser())
            .await
            .expect("expired"),
        None
    );
    clock.set(T0 + 10);
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let tasks: Vec<_> = database
        .racing_connections(8)
        .await
        .into_iter()
        .map(|db| {
            let (store, clock, barrier, raced) =
                (store.clone(), clock.clone(), barrier.clone(), raced.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                consume_pending(&db, &store, &*clock, &raced, &browser()).await
            })
        })
        .collect();
    let mut winners = 0;
    for task in tasks {
        if task
            .await
            .expect("task")
            .expect("no contender fails")
            .is_some()
        {
            winners += 1;
        }
    }
    assert_eq!(winners, 1);
    database.cleanup().await;
}

/// An offer of a shape this store does not write (an unknown basis, a confirmed-email offer
/// without an email or with an empty one, a password offer with an email) reads as no offer:
/// fail closed.
async fn stored_offers_fail_closed(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = ManualClock::at(T0);
    let (flow, _) = pending_flow(db, &store, &*clock, "tampered").await;
    for (basis, email) in [
        ("magic", "NULL"),
        ("confirmed_email", "NULL"),
        ("confirmed_email", "''"),
        ("password", "'owner@example.com'"),
    ] {
        db.execute_unprepared(&format!(
            "UPDATE {PENDING_TABLE} SET offer_account_id = 7, offer_basis = '{basis}', \
             offer_email = {email} WHERE flow_hash = '{}'",
            flow.as_str()
        ))
        .await
        .expect("tamper");
        assert_eq!(
            lock_pending(db, &store, &*clock, &flow, &browser())
                .await
                .expect("live")
                .offer,
            None,
            "{basis} with {email}"
        );
    }
    database.cleanup().await;
}

// --- Cleanup and values --------------------------------------------------------------------------

/// `delete_expired` deletes at most `limit` expired flows, login flows first, and never a live
/// one.
async fn delete_expired_honours_the_limit(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = ManualClock::at(T0);
    for index in 0..3 {
        let (state, binding) = (StateHash::of(&format!("old-{index}")), browser());
        start(db, &store, &*clock, new_login(&state, &binding))
            .await
            .expect("start");
    }
    pending_flow(db, &store, &*clock, "old-pending").await;
    clock.set(T0 + i64::from(PENDING_TTL));
    let (state, binding) = (StateHash::of("live"), browser());
    start(db, &store, &*clock, new_login(&state, &binding))
        .await
        .expect("live login");
    pending_flow(db, &store, &*clock, "live-pending").await;
    // Expired: the 3 old logins, the old pending flow and the login it was made from.
    let two = NonZeroU32::new(2).expect("limit");
    assert_eq!(store.delete_expired(&*clock, two).await.expect("delete"), 2);
    assert_eq!(count(db, LOGIN_TABLE).await, 4);
    assert_eq!(
        store
            .delete_expired(&*clock, NonZeroU32::MAX)
            .await
            .expect("delete"),
        3
    );
    assert_eq!(count(db, LOGIN_TABLE).await, 2, "the live logins stay");
    assert_eq!(
        count(db, PENDING_TABLE).await,
        1,
        "the live pending flow stays"
    );
    assert_eq!(
        store
            .delete_expired(&*clock, NonZeroU32::MAX)
            .await
            .expect("nothing left"),
        0
    );
    database.cleanup().await;
}

/// Values a column cannot hold are refused before any write; a zero lifetime and one leading past
/// 9999-12-31 are refused.
async fn values_are_refused_before_writing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = ManualClock::at(T0);
    let (state, binding) = (StateHash::of("refused"), browser());
    let long_nonce = "n".repeat(513);
    let long_uri = format!("https://{}", "u".repeat(2041));
    for (flow, field, problem) in [
        (
            NewLoginFlow {
                nonce: Some(&long_nonce),
                ..new_login(&state, &binding)
            },
            ExternalAuthField::Nonce,
            ExternalAuthFieldProblem::TooLong { max_bytes: 512 },
        ),
        (
            NewLoginFlow {
                redirect_uri: &long_uri,
                ..new_login(&state, &binding)
            },
            ExternalAuthField::RedirectUri,
            ExternalAuthFieldProblem::TooLong { max_bytes: 2048 },
        ),
        (
            NewLoginFlow {
                return_path: "",
                ..new_login(&state, &binding)
            },
            ExternalAuthField::ReturnPath,
            ExternalAuthFieldProblem::Empty,
        ),
    ] {
        let error = start(db, &store, &*clock, flow).await.expect_err("refused");
        assert!(
            matches!(error, ExternalAuthStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem),
            "{error}"
        );
    }
    assert!(matches!(
        FlowLifetime::from_secs(0),
        Err(ExternalAuthStoreError::InvalidEntry {
            field: ExternalAuthField::Lifetime,
            problem: ExternalAuthFieldProblem::NotPositive
        })
    ));
    clock.set(253_402_300_799 - 10);
    let error = start(db, &store, &*clock, new_login(&state, &binding))
        .await
        .expect_err("past the stored range");
    assert!(matches!(
        error,
        ExternalAuthStoreError::InvalidEntry {
            field: ExternalAuthField::Lifetime,
            problem: ExternalAuthFieldProblem::OutsideStoredRange
        }
    ));
    clock.set(-1);
    assert!(matches!(
        start(db, &store, &*clock, new_login(&state, &binding)).await,
        Err(ExternalAuthStoreError::Clock)
    ));
    assert_eq!(count(db, LOGIN_TABLE).await, 0);
    database.cleanup().await;
}

/// The hashes are SHA-256 in lowercase hex, never the secret itself.
#[test]
fn flow_keys_are_hashes() {
    let state = StateHash::of("state");
    assert_eq!(state.as_str().len(), 64);
    assert!(
        state
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(state.as_str(), crate::normalize::state_hash("state"));
    assert_ne!(BrowserBinding::of("a"), BrowserBinding::of("b"));
    assert_eq!(
        FlowHash::of("t").as_str(),
        crate::normalize::token_hash("t")
    );
}

// --- Backends ------------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    login_flows_are_bound_and_single_use(backend).await;
    concurrent_callbacks_have_one_winner(backend).await;
    if backend != Backend::Sqlite {
        a_callback_reads_the_clock_after_the_lock(backend).await;
    }
    a_consumption_rolls_back_with_the_transaction(backend).await;
    pending_flows_follow_their_browser(backend).await;
    pending_flows_expire_and_are_consumed_once(backend).await;
    stored_offers_fail_closed(backend).await;
    delete_expired_honours_the_limit(backend).await;
    values_are_refused_before_writing(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_flows() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_flows() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_flows() {
    contract(Backend::MySql).await;
}
