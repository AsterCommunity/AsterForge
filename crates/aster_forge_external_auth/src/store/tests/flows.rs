//! The login and pending flow tables on every backend: single consumption (also across
//! independent pools), browser binding, exact expiry at microsecond precision, the clock read
//! after the lock (consumptions and inserts), offers and their fail-closed decoding, rollback,
//! bounded expiry cleanup that keeps what it deleted, and refused values.

use std::num::NonZeroU32;
use std::sync::Arc;

use aster_forge_auth::stage::Flow;
use aster_forge_auth::{AccountId, with_auth_transaction};
use aster_forge_db::interleave::Scenario;
use aster_forge_utils::time::Clock;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, EntityTrait as _, QueryFilter as _,
};

use super::super::flows::{
    BrowserBinding, ExternalAuthFlowStore, FlowHash, FlowLifetime, LinkOffer, LoginFlow,
    NewLoginFlow, PendingFlow, PendingIdentity, StateHash,
};
use super::super::{login_flow, pending_flow};
use crate::test_database::{Backend, LockAwareClock, SecondsClock, TestDatabase, stores};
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

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

const MICROSECOND: TimeDelta = TimeDelta::microseconds(1);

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

/// A login flow started and consumed by its callback: the origin of a pending flow.
async fn consumed_origin(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    token: &str,
) -> LoginFlow {
    let state = StateHash::of(&format!("state-for-{token}"));
    let binding = browser();
    start(db, store, clock, new_login(&state, &binding))
        .await
        .expect("start");
    consume_login(db, store, clock, &state, &binding)
        .await
        .expect("consume")
        .expect("live")
}

/// Creates the pending flow `flow` from `origin`; with `roll_back`, the transaction then rolls
/// back (returning [`ExternalAuthStoreError::Clock`]).
async fn insert_pending(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    origin: &LoginFlow,
    flow: &FlowHash,
    roll_back: bool,
) -> Outcome<PendingFlow> {
    let (namespace, subject) = (
        IdentityNamespace::new("https://github.com").expect("namespace"),
        IdentitySubject::new("12345").expect("subject"),
    );
    with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        let created = store
            .insert_pending_in(
                &flow_stage,
                clock,
                origin,
                flow,
                PendingIdentity {
                    namespace: &namespace,
                    subject: &subject,
                    provider_email: Some("alice@example.com"),
                    display_name: Some("Alice"),
                    preferred_username: Some("alice"),
                },
                ttl(PENDING_TTL),
            )
            .await?;
        if roll_back {
            return Err(ExternalAuthStoreError::Clock);
        }
        Ok(created)
    })
    .await
}

/// A login flow started and consumed at the clock's time, and a pending flow created from it.
async fn pending_flow(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    token: &str,
) -> (FlowHash, PendingFlow) {
    let origin = consumed_origin(db, store, clock, token).await;
    let flow = FlowHash::of(token);
    let pending = insert_pending(db, store, clock, &origin, &flow, false).await;
    (flow, pending.expect("pending flow"))
}

/// Starts a login flow in a transaction that then rolls back.
async fn start_rolled_back(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    clock: &dyn Clock,
    flow: NewLoginFlow<'_>,
) -> Outcome<()> {
    with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .insert_login_in(&flow_stage, clock, flow, ttl(LOGIN_TTL))
            .await?;
        Err(ExternalAuthStoreError::Clock)
    })
    .await
}

async fn set_login_expiry(db: &DatabaseConnection, state: &StateHash, expires_at: DateTime<Utc>) {
    login_flow::Entity::update_many()
        .col_expr(login_flow::Column::ExpiresAt, Expr::value(expires_at))
        .filter(login_flow::Column::StateHash.eq(state.as_str()))
        .exec(db)
        .await
        .expect("set the expiry");
}

async fn set_pending_expiry(db: &DatabaseConnection, flow: &FlowHash, expires_at: DateTime<Utc>) {
    pending_flow::Entity::update_many()
        .col_expr(pending_flow::Column::ExpiresAt, Expr::value(expires_at))
        .filter(pending_flow::Column::FlowHash.eq(flow.as_str()))
        .exec(db)
        .await
        .expect("set the expiry");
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
    let clock = SecondsClock::at(T0);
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
    assert_eq!(consumed.binding(), &binding);
    assert_eq!(consumed.provider(), GITHUB);
    assert_eq!(consumed.nonce(), Some("nonce-1"));
    assert_eq!(consumed.pkce_verifier(), Some("verifier-1"));
    assert_eq!(
        consumed.redirect_uri(),
        "https://drive.example.com/api/auth/external/callback"
    );
    assert_eq!(consumed.return_path(), "/files");
    assert_eq!(consumed.created_at(), at(T0));
    assert_eq!(consumed.expires_at(), expires_at);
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
    let clock = SecondsClock::at(T0);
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
        &*SecondsClock::at(T0),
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
    let clock = SecondsClock::at(T0);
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

/// Expiry is compared at microsecond precision on every backend: a flow whose stored expiry is
/// one microsecond after the reading is live and reads back with that expiry, and one whose
/// expiry is one microsecond before it is dead.
async fn login_expiry_has_microsecond_precision(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = SecondsClock::at(T0);
    let (live, dead, binding) = (
        StateHash::of("micro-live"),
        StateHash::of("micro-dead"),
        browser(),
    );
    for state in [&live, &dead] {
        start(db, &store, &*clock, new_login(state, &binding))
            .await
            .expect("start");
    }
    let reading = T0 + 60;
    set_login_expiry(db, &live, at(reading) + MICROSECOND).await;
    set_login_expiry(db, &dead, at(reading) - MICROSECOND).await;
    clock.set(reading);
    let consumed = consume_login(db, &store, &*clock, &live, &binding)
        .await
        .expect("consume")
        .expect("live one microsecond before its expiry");
    assert_eq!(consumed.expires_at(), at(reading) + MICROSECOND);
    assert_eq!(
        consume_login(db, &store, &*clock, &dead, &binding)
            .await
            .expect("consume"),
        None,
        "dead one microsecond after its expiry"
    );
    database.cleanup().await;
}

/// D1 for inserts (`PostgreSQL` and `MySQL`): a login flow whose insert waited for a lock is
/// dated after the wait and lives its whole lifetime from then. Another transaction inserted the
/// same key and pauses after its insert, holding the key; the second insert waits for it (seen in
/// the lock-wait view) while the clock reads `T0`. The clock then moves to `T0 + 60` and the
/// first rolls back; the second, paused right after its insert, has read no clock yet, and its
/// flow is created at `T0 + 60`.
async fn a_login_insert_reads_the_clock_after_the_insert(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let (_, store) = stores(&database.db).await;
    let (state, binding) = (StateHash::of("contended"), browser());
    let mut connections = database.racing_connections(2).await;
    let (waiter_db, holder_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let scenario = Scenario::new();
    let inserted = scenario.arm("external_auth_flows.inserted").expect("arm");
    let holder = scenario.spawn("holder", {
        let (store, state, binding) = (store.clone(), state.clone(), binding.clone());
        async move {
            let clock = SecondsClock::at(T0);
            start_rolled_back(&holder_db, &store, &*clock, new_login(&state, &binding)).await
        }
    });
    let holder_paused = inserted.reached().await.expect("the holder inserted");
    let clock = LockAwareClock::new(T0, T0 + 60);
    let waiter = scenario.spawn("waiter", {
        let (store, clock, state, binding) =
            (store.clone(), clock.clone(), state.clone(), binding.clone());
        async move { start(&waiter_db, &store, &*clock, new_login(&state, &binding)).await }
    });
    database.wait_for_lock_waiter(|| waiter.is_finished()).await;
    clock.release();
    holder_paused.release();
    assert!(matches!(
        holder.join().await.expect("holder"),
        Err(ExternalAuthStoreError::Clock)
    ));
    let waiter_paused = inserted.reached().await.expect("the waiter inserted");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "no clock read before the insert"
    );
    waiter_paused.release();
    let expires_at = waiter.join().await.expect("waiter").expect("start");
    assert_eq!(expires_at, at(T0 + 60 + i64::from(LOGIN_TTL)));
    assert_eq!(clock.reads_while_held(), 0);
    let consumed = consume_login(
        &database.db,
        &store,
        &*SecondsClock::at(T0 + 60 + i64::from(LOGIN_TTL) - 1),
        &state,
        &binding,
    )
    .await
    .expect("consume")
    .expect("live for its whole lifetime after the wait");
    assert_eq!(consumed.created_at(), at(T0 + 60));
    database.cleanup().await;
}

/// Which flow [`consume_on`] consumes.
#[derive(Clone)]
enum Consumed {
    Login(StateHash),
    Pending(FlowHash),
}

/// Consumes `target` for `binding` on its own pool, then closes the pool; whether it got the flow.
async fn consume_on(
    db: DatabaseConnection,
    store: ExternalAuthFlowStore,
    clock: Arc<dyn Clock>,
    target: Consumed,
    binding: BrowserBinding,
) -> Outcome<bool> {
    let consumed = match &target {
        Consumed::Login(state) => consume_login(&db, &store, &*clock, state, &binding)
            .await
            .map(|flow| flow.is_some()),
        Consumed::Pending(flow) => consume_pending(&db, &store, &*clock, flow, &binding)
            .await
            .map(|flow| flow.is_some()),
    };
    db.close().await.expect("close");
    consumed
}

/// Single consumption across independent pools (on `SQLite`, writer pools on the same file, as
/// product processes open it): the first consumer pauses holding the flow (on `SQLite`, the
/// writer lock its `BEGIN IMMEDIATE` took). On `PostgreSQL` and `MySQL` the second is seen waiting
/// in the lock-wait view. `SQLite` has no lock-wait view, so a consumer on a pool with a 100 ms
/// busy timeout shows where it contends: it fails with a lock timeout at its BEGIN, having never
/// read the clock (a deferred BEGIN would read the unconsumed row and the clock first, and fail
/// only at its write). Then, on every backend, a consumer with the normal busy timeout started
/// while the first holds the flow gets `None` once the first commits: no busy error and no second
/// payload. Login flows, then pending flows.
async fn independent_pools_consume_once(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let (_, store) = stores(&database.db).await;
    let clock = SecondsClock::at(T0);
    let (state, binding) = (StateHash::of("two-pools"), browser());
    start(&database.db, &store, &*clock, new_login(&state, &binding))
        .await
        .expect("start");
    let (flow, _) = pending_flow(&database.db, &store, &*clock, "two-pools").await;
    for point in [
        "external_auth_login_flows.consume.locked",
        "external_auth_pending_flows.locked",
    ] {
        let mut pools = database.independent_connections(2).await;
        let (second_db, first_db) = (pools.pop().expect("one"), pools.pop().expect("two"));
        let target = if point == "external_auth_pending_flows.locked" {
            Consumed::Pending(flow.clone())
        } else {
            Consumed::Login(state.clone())
        };
        let consume = |db: DatabaseConnection, clock: Arc<dyn Clock>| {
            consume_on(db, store.clone(), clock, target.clone(), browser())
        };
        let scenario = Scenario::new();
        let locked = scenario.arm(point).expect("arm");
        let first = scenario.spawn("first", consume(first_db, clock.clone()));
        let first_holds = locked.reached().await.expect("the first holds the flow");
        if backend == Backend::Sqlite {
            // The clock counts every read while the first holds the writer lock (never released
            // here), and the impatient pool gives up after its busy timeout: no sleep, no race.
            let impatient_clock = LockAwareClock::new(T0, T0);
            let impatient = consume(
                database.impatient_sqlite_pool().await,
                impatient_clock.clone(),
            )
            .await
            .expect_err("the writer lock is held");
            assert!(
                matches!(
                    &impatient,
                    ExternalAuthStoreError::Database(error)
                        if error.database_error_kind()
                            == Some(aster_forge_db::DatabaseErrorKind::LockTimeout)
                ),
                "{point}: a lock timeout, not {impatient:?}"
            );
            assert_eq!(
                impatient_clock.reads_while_held(),
                0,
                "{point}: it contended at BEGIN, before reading the flow or the clock"
            );
        }
        let (connected, reached) = tokio::sync::oneshot::channel();
        let second_consumption = consume(second_db.clone(), clock.clone());
        let second = tokio::spawn(async move {
            second_db.ping().await.expect("the second pool connects");
            connected.send(()).expect("signal");
            second_consumption.await
        });
        reached.await.expect("the second connected");
        if backend != Backend::Sqlite {
            database.wait_for_lock_waiter(|| second.is_finished()).await;
        }
        first_holds.release();
        assert!(
            first.join().await.expect("first").expect("first consumes"),
            "{point}"
        );
        assert!(
            !second.await.expect("second").expect("no busy error"),
            "{point}: no second payload"
        );
    }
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
    let clock = SecondsClock::at(T0);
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

/// A pending flow is live until one second before `expires_at` and dead at it; one microsecond
/// before it is live too, now that readings carry microseconds (#219), and a clock stepped back
/// an hour after the insert keeps it live (no wrap, no panic); eight concurrent consumptions of
/// a live one have exactly one winner.
async fn pending_flows_expire_and_are_consumed_once(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let (_, store) = stores(&database.db).await;
    let clock = SecondsClock::at(T0);
    let (expiring, _) = pending_flow(&database.db, &store, &*clock, "expiring").await;
    let (raced, _) = pending_flow(&database.db, &store, &*clock, "raced").await;
    let expires = T0 + i64::from(PENDING_TTL);
    clock.set(expires - 1);
    assert!(
        lock_pending(&database.db, &store, &*clock, &expiring, &browser())
            .await
            .is_some()
    );
    clock.set(T0 - 3_600);
    assert!(
        lock_pending(&database.db, &store, &*clock, &expiring, &browser())
            .await
            .is_some(),
        "an hour behind: still live"
    );
    clock.set(expires);
    clock.advance_micros(-1);
    assert!(
        lock_pending(&database.db, &store, &*clock, &expiring, &browser())
            .await
            .is_some(),
        "one microsecond before expires_at"
    );
    clock.advance_micros(1);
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

/// Pending flows also compare their expiry at microsecond precision on every backend.
async fn pending_expiry_has_microsecond_precision(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = SecondsClock::at(T0);
    let (live, _) = pending_flow(db, &store, &*clock, "micro-live").await;
    let (dead, _) = pending_flow(db, &store, &*clock, "micro-dead").await;
    let reading = T0 + 60;
    set_pending_expiry(db, &live, at(reading) + MICROSECOND).await;
    set_pending_expiry(db, &dead, at(reading) - MICROSECOND).await;
    clock.set(reading);
    assert_eq!(
        lock_pending(db, &store, &*clock, &live, &browser())
            .await
            .expect("live one microsecond before its expiry")
            .expires_at,
        at(reading) + MICROSECOND
    );
    assert_eq!(
        lock_pending(db, &store, &*clock, &dead, &browser()).await,
        None,
        "dead one microsecond after its expiry"
    );
    database.cleanup().await;
}

/// D1 for the pending insert (`PostgreSQL` and `MySQL`), as for login flows: a pending flow whose
/// insert waited for another transaction's insert of the same key is dated after the wait.
async fn a_pending_insert_reads_the_clock_after_the_insert(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let (_, store) = stores(&database.db).await;
    let origin = consumed_origin(&database.db, &store, &*SecondsClock::at(T0), "origin").await;
    let flow = FlowHash::of("contended-pending");
    let mut connections = database.racing_connections(2).await;
    let (waiter_db, holder_db) = (
        connections.pop().expect("one"),
        connections.pop().expect("two"),
    );
    let scenario = Scenario::new();
    let inserted = scenario.arm("external_auth_flows.inserted").expect("arm");
    let holder = scenario.spawn("holder", {
        let (store, origin, flow) = (store.clone(), origin.clone(), flow.clone());
        async move {
            let clock = SecondsClock::at(T0);
            insert_pending(&holder_db, &store, &*clock, &origin, &flow, true).await
        }
    });
    let holder_paused = inserted.reached().await.expect("the holder inserted");
    let clock = LockAwareClock::new(T0, T0 + 60);
    let waiter = scenario.spawn("waiter", {
        let (store, clock, origin, flow) =
            (store.clone(), clock.clone(), origin.clone(), flow.clone());
        async move { insert_pending(&waiter_db, &store, &*clock, &origin, &flow, false).await }
    });
    database.wait_for_lock_waiter(|| waiter.is_finished()).await;
    clock.release();
    holder_paused.release();
    assert!(matches!(
        holder.join().await.expect("holder"),
        Err(ExternalAuthStoreError::Clock)
    ));
    let waiter_paused = inserted.reached().await.expect("the waiter inserted");
    assert_eq!(
        clock.reads_while_held(),
        0,
        "no clock read before the insert"
    );
    waiter_paused.release();
    let created = waiter.join().await.expect("waiter").expect("insert");
    assert_eq!(created.created_at, at(T0 + 60));
    assert_eq!(created.expires_at, at(T0 + 60 + i64::from(PENDING_TTL)));
    assert_eq!(clock.reads_while_held(), 0);
    assert_eq!(
        lock_pending(
            &database.db,
            &store,
            &*SecondsClock::at(T0 + 60 + i64::from(PENDING_TTL) - 1),
            &flow,
            &browser(),
        )
        .await,
        Some(created),
        "stored as returned, live for its whole lifetime after the wait"
    );
    database.cleanup().await;
}

/// An offer of a shape this store does not write (an unknown basis, a confirmed-email offer
/// without an email or with an empty one, a password offer with an email) reads as no offer:
/// fail closed.
async fn stored_offers_fail_closed(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = SecondsClock::at(T0);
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
    let clock = SecondsClock::at(T0);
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

/// A failure reading the pending table keeps the login flows the same call already deleted: the
/// pending table is gone, the call fails, and the expired login flows are deleted anyway.
async fn a_failed_pending_read_keeps_the_login_cleanup(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = SecondsClock::at(T0);
    for index in 0..2 {
        let (state, binding) = (StateHash::of(&format!("stale-{index}")), browser());
        start(db, &store, &*clock, new_login(&state, &binding))
            .await
            .expect("start");
    }
    db.execute_unprepared(&format!("DROP TABLE {PENDING_TABLE}"))
        .await
        .expect("the pending table becomes unreadable");
    clock.set(T0 + i64::from(LOGIN_TTL));
    assert!(matches!(
        store.delete_expired(&*clock, NonZeroU32::MAX).await,
        Err(ExternalAuthStoreError::Database(_))
    ));
    assert_eq!(count(db, LOGIN_TABLE).await, 0, "the login cleanup stays");
    database.cleanup().await;
}

/// Values a column cannot hold are refused before any write, and a zero lifetime is refused; an
/// expiry at the last storable second is accepted, and a clock before the epoch fails.
async fn values_are_refused_before_writing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = SecondsClock::at(T0);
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
    // The last storable second as the expiry is accepted.
    let edge = StateHash::of("edge");
    clock.set(253_402_300_799 - i64::from(LOGIN_TTL));
    assert_eq!(
        start(db, &store, &*clock, new_login(&edge, &binding))
            .await
            .expect("expires at the last storable second"),
        at(253_402_300_799)
    );
    clock.set(-1);
    assert!(matches!(
        start(db, &store, &*clock, new_login(&state, &binding)).await,
        Err(ExternalAuthStoreError::Clock)
    ));
    assert_eq!(
        count(db, LOGIN_TABLE).await,
        1,
        "only the edge flow was written"
    );
    database.cleanup().await;
}

/// An expiry past `LATEST_STORABLE` is found only after the insert (the clock is read after it), so it
/// is [`ExternalAuthStoreError::Clock`], never `InvalidEntry` (which promises nothing was
/// written). Through `with_auth_transaction` the insert rolls back, for login and pending flows
/// alike; a caller that swallows the error and commits keeps a row dated at the epoch, which no
/// step takes and the cleanup removes.
async fn an_expiry_past_the_stored_range_fails_after_the_insert(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    let (_, store) = stores(db).await;
    let clock = SecondsClock::at(T0);
    let binding = browser();
    let origin = consumed_origin(db, &store, &*clock, "late-origin").await;
    let (logins, pendings) = (count(db, LOGIN_TABLE).await, count(db, PENDING_TABLE).await);
    // One second past the last start whose expiry is storable: the clock reading itself is
    // storable, `now + lifetime` is not.
    clock.set(253_402_300_799 - i64::from(LOGIN_TTL) + 1);
    let late = StateHash::of("late");
    let error = start(db, &store, &*clock, new_login(&late, &binding))
        .await
        .expect_err("login expiry past the stored range");
    assert!(matches!(error, ExternalAuthStoreError::Clock), "{error}");
    clock.set(253_402_300_799 - i64::from(PENDING_TTL) + 1);
    let error = insert_pending(db, &store, &*clock, &origin, &FlowHash::of("late"), false)
        .await
        .expect_err("pending expiry past the stored range");
    assert!(matches!(error, ExternalAuthStoreError::Clock), "{error}");
    assert_eq!(
        count(db, LOGIN_TABLE).await,
        logins,
        "the login insert rolled back"
    );
    assert_eq!(
        count(db, PENDING_TABLE).await,
        pendings,
        "the pending insert rolled back"
    );
    // A caller that ignores the error and commits anyway.
    clock.set(253_402_300_799 - i64::from(LOGIN_TTL) + 1);
    let swallowed: Outcome<()> = with_auth_transaction(db, async |auth| {
        let flow_stage = auth.advance::<Flow>();
        let inserted = store
            .insert_login_in(
                &flow_stage,
                &*clock,
                new_login(&late, &binding),
                ttl(LOGIN_TTL),
            )
            .await;
        assert!(
            matches!(inserted, Err(ExternalAuthStoreError::Clock)),
            "{inserted:?}"
        );
        Ok(())
    })
    .await;
    swallowed.expect("committed anyway");
    let row = login_flow::Entity::find_by_id(late.as_str().to_owned())
        .one(db)
        .await
        .expect("read")
        .expect("the committed row");
    assert_eq!(
        (row.created_at, row.expires_at),
        (DateTime::UNIX_EPOCH, DateTime::UNIX_EPOCH),
        "unstamped"
    );
    clock.set(T0);
    assert!(
        consume_login(db, &store, &*clock, &late, &binding)
            .await
            .expect("consume")
            .is_none(),
        "already expired"
    );
    database.cleanup().await;
}

/// Stored times are readings through the shared check (#219): microseconds, between the epoch
/// and `LATEST_STORABLE` (9999-12-31T23:59:59.499999Z); a time derived from a reading past that
/// is refused.
#[test]
fn stored_times_are_microseconds() {
    use aster_forge_utils::time::{LATEST_STORABLE, ManualClock};
    let read = |at: DateTime<Utc>| super::super::read_clock(&ManualClock::new(at)).ok();
    let time = |seconds, nanos| DateTime::from_timestamp(seconds, nanos).expect("time");
    assert_eq!(read(time(T0, 123_456_789)), Some(time(T0, 123_456_000)));
    assert_eq!(read(DateTime::UNIX_EPOCH), Some(DateTime::UNIX_EPOCH));
    assert_eq!(read(time(-1, 999_999_999)), None, "before the epoch");
    assert_eq!(read(LATEST_STORABLE), Some(LATEST_STORABLE));
    assert_eq!(
        read(LATEST_STORABLE + chrono::TimeDelta::microseconds(1)),
        None,
        "after the last stored time"
    );
    let second = TimeDelta::seconds(1);
    assert_eq!(
        super::super::stored_after(LATEST_STORABLE - second, second),
        Some(LATEST_STORABLE)
    );
    assert_eq!(
        super::super::stored_after(
            LATEST_STORABLE - second,
            second + TimeDelta::microseconds(1)
        ),
        None
    );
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
    login_expiry_has_microsecond_precision(backend).await;
    concurrent_callbacks_have_one_winner(backend).await;
    independent_pools_consume_once(backend).await;
    if backend != Backend::Sqlite {
        a_callback_reads_the_clock_after_the_lock(backend).await;
        a_login_insert_reads_the_clock_after_the_insert(backend).await;
        a_pending_insert_reads_the_clock_after_the_insert(backend).await;
    }
    a_consumption_rolls_back_with_the_transaction(backend).await;
    pending_flows_follow_their_browser(backend).await;
    pending_expiry_has_microsecond_precision(backend).await;
    pending_flows_expire_and_are_consumed_once(backend).await;
    stored_offers_fail_closed(backend).await;
    delete_expired_honours_the_limit(backend).await;
    a_failed_pending_read_keeps_the_login_cleanup(backend).await;
    values_are_refused_before_writing(backend).await;
    an_expiry_past_the_stored_range_fails_after_the_insert(backend).await;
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
