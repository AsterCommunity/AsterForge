//! The login and pending flow tables on every backend: single consumption (also across
//! independent pools), browser binding, exact expiry at microsecond precision, the clock read
//! after the lock (consumptions and inserts), rollback,
//! bounded expiry cleanup that keeps what it deleted, and refused values.

use aster_forge_db::ExecuteSql as _;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::AuthConnection;
use crate::stage::Flow;
use aster_forge_db::lock::StampError;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_db::testing::lock_wait::{
    Session, assert_contends, short_lock_waits, wait_for_lock_waiter,
};
use aster_forge_db::transaction::with_transaction;
use aster_forge_utils::time::TimestampProblem;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, EntityTrait as _, QueryFilter as _,
};

use super::super::flows::{
    BrowserBinding, ExternalAuthFlowStore, FlowHash, FlowLifetime, LoginFlow, NewLoginFlow,
    PendingFlow, PendingIdentity, StateHash,
};
use super::super::{login_flow, pending_flow};
use crate::external::store::{
    ExternalAuthField, ExternalAuthStoreError, IdentityNamespace, IdentitySubject, ProviderId,
};
use crate::testing::{Backend, SecondsClock, independent_connections, racing_connections, stores};
use aster_forge_db::testing::clock::LockAwareClock;
use aster_forge_external_auth::ExternalAuthFieldProblem;

const LOGIN_TABLE: &str = "aster_forge_external_auth_login_flows";
pub(super) const PENDING_TABLE: &str = "aster_forge_external_auth_pending_flows";
/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;
const LOGIN_TTL: u32 = 300;
const PENDING_TTL: u32 = 1800;
const GITHUB: ProviderId = ProviderId::new(1);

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
    flow: NewLoginFlow<'_>,
) -> Outcome<chrono::DateTime<chrono::Utc>> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .insert_login_in(&flow_stage, flow, ttl(LOGIN_TTL))
            .await
    })
    .await
}

async fn consume_login(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    state: &StateHash,
    binding: &BrowserBinding,
) -> Outcome<Option<LoginFlow>> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store.consume_login_in(&flow_stage, state, binding).await
    })
    .await
}

/// A login flow started and consumed by its callback: the origin of a pending flow.
async fn consumed_origin(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    token: &str,
) -> LoginFlow {
    let state = StateHash::of(&format!("state-for-{token}"));
    let binding = browser();
    start(db, store, new_login(&state, &binding))
        .await
        .expect("start");
    consume_login(db, store, &state, &binding)
        .await
        .expect("consume")
        .expect("live")
}

/// How a test transaction ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Then {
    Commit,
    /// Rolled back, returning [`ExternalAuthStoreError::Clock`].
    RollBack,
}

/// Creates the pending flow `flow` from `origin`, then ends the transaction as `then` says.
async fn insert_pending(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    origin: &LoginFlow,
    flow: &FlowHash,
    then: Then,
) -> Outcome<PendingFlow> {
    let (namespace, subject) = (
        IdentityNamespace::new("https://github.com").expect("namespace"),
        IdentitySubject::new("12345").expect("subject"),
    );
    with_transaction(&AuthConnection::new(db), async |auth| {
        let flow_stage = auth.advance::<Flow>();
        let created = store
            .insert_pending_in(
                &flow_stage,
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
        if then == Then::RollBack {
            return Err(ExternalAuthStoreError::Clock(
                aster_forge_utils::time::TimestampProblem::AfterYear9999,
            ));
        }
        Ok(created)
    })
    .await
}

/// A login flow started and consumed at the clock's time, and a pending flow created from it.
pub(super) async fn pending_flow(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    token: &str,
) -> (FlowHash, PendingFlow) {
    let origin = consumed_origin(db, store, token).await;
    let flow = FlowHash::of(token);
    let pending = insert_pending(db, store, &origin, &flow, Then::Commit).await;
    (flow, pending.expect("pending flow"))
}

/// Starts a login flow in a transaction that then rolls back.
async fn start_rolled_back(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    flow: NewLoginFlow<'_>,
) -> Outcome<()> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store
            .insert_login_in(&flow_stage, flow, ttl(LOGIN_TTL))
            .await?;
        Err(ExternalAuthStoreError::Clock(
            aster_forge_utils::time::TimestampProblem::AfterYear9999,
        ))
    })
    .await
}

/// The login flow `state` as stored (consumed or not), read through the entity: what the store
/// recorded beyond what a consumption returns.
async fn stored_login(db: &DatabaseConnection, state: &StateHash) -> login_flow::Model {
    login_flow::Entity::find()
        .filter(login_flow::Column::StateHash.eq(state.as_str()))
        .one(db)
        .await
        .expect("read")
        .expect("a login flow")
}

async fn set_login_expiry(db: &DatabaseConnection, state: &StateHash, expires_at: DateTime<Utc>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: moves one login flow's expiry outside the store"
    )]
    login_flow::Entity::update_many()
        .col_expr(login_flow::Column::ExpiresAt, Expr::value(expires_at))
        .filter(login_flow::Column::StateHash.eq(state.as_str()))
        .exec(db)
        .await
        .expect("set the expiry");
}

async fn set_pending_expiry(db: &DatabaseConnection, flow: &FlowHash, expires_at: DateTime<Utc>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: moves one pending flow's expiry outside the store"
    )]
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
    flow: &FlowHash,
    binding: &BrowserBinding,
) -> Option<PendingFlow> {
    let locked: Outcome<Option<PendingFlow>> =
        with_transaction(&AuthConnection::new(db), async |auth| {
            let flow_stage = auth.advance::<Flow>();
            store.lock_pending_in(&flow_stage, flow, binding).await
        })
        .await;
    locked.expect("lock")
}

/// Extends `flow` by 15 minutes, capped 60 minutes after its creation: its new expiry.
async fn extend(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    flow: &FlowHash,
    binding: &BrowserBinding,
) -> Option<DateTime<Utc>> {
    let extended: Outcome<Option<DateTime<Utc>>> =
        with_transaction(&AuthConnection::new(db), async |auth| {
            let flow_stage = auth.advance::<Flow>();
            store
                .extend_pending_in(&flow_stage, flow, binding, ttl(900), ttl(3600))
                .await
        })
        .await;
    extended.expect("extend")
}

async fn consume_pending(
    db: &DatabaseConnection,
    store: &ExternalAuthFlowStore,
    flow: &FlowHash,
    binding: &BrowserBinding,
) -> Outcome<Option<PendingFlow>> {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let flow_stage = auth.advance::<Flow>();
        store.consume_pending_in(&flow_stage, flow, binding).await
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

// --- Pending flows -------------------------------------------------------------------------------

// --- Cleanup and values --------------------------------------------------------------------------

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
    assert_eq!(aster_forge_crypto::TokenHash::of("state"), state.as_str());
    assert_ne!(BrowserBinding::of("a"), BrowserBinding::of("b"));
    assert_eq!(
        aster_forge_crypto::TokenHash::of("t"),
        FlowHash::of("t").as_str()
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
        #[cfg(feature = "database-container-tests")]
        {
            sweep::a_cleanup_skips_a_held_flow(backend).await;
            sweep::a_cleanup_skips_a_batch_another_cleanup_holds(backend).await;
        }
    }
    a_consumption_rolls_back_with_the_transaction(backend).await;
    pending_flows_follow_their_browser(backend).await;
    an_extension_stops_at_the_cap(backend).await;
    pending_expiry_has_microsecond_precision(backend).await;
    pending_flows_expire_and_are_consumed_once(backend).await;
    delete_expired_honours_the_limit(backend).await;
    the_external_upkeep_deletes_expired_flows(backend).await;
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

mod cleanup;
mod login;
mod pending;
#[cfg(feature = "database-container-tests")]
mod sweep;

use cleanup::{
    a_failed_pending_read_keeps_the_login_cleanup,
    an_expiry_past_the_stored_range_fails_after_the_insert, delete_expired_honours_the_limit,
    the_external_upkeep_deletes_expired_flows, values_are_refused_before_writing,
};
use login::{
    a_callback_reads_the_clock_after_the_lock, a_consumption_rolls_back_with_the_transaction,
    a_login_insert_reads_the_clock_after_the_insert, concurrent_callbacks_have_one_winner,
    login_expiry_has_microsecond_precision, login_flows_are_bound_and_single_use,
};
use pending::{
    a_pending_insert_reads_the_clock_after_the_insert, an_extension_stops_at_the_cap,
    independent_pools_consume_once, pending_expiry_has_microsecond_precision,
    pending_flows_expire_and_are_consumed_once, pending_flows_follow_their_browser,
};
