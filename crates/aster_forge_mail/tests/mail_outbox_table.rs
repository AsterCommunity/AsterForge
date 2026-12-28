//! The mail outbox table through its public API, on every backend (`SQLite` always; `PostgreSQL`
//! and `MySQL` with `database-container-tests`). Tables are created only by this crate's
//! migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the mail set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, invalid requests, `create_in` following the
//!   product transaction (`with_transaction`, passed as is or lent through a `TransactionRef`),
//!   and a dispatch pass end to end. `create_in` takes only a transaction, so a mail queued on its
//!   own is queued through `enqueue`, a `with_transaction` of its own. Every delivery of a row, a
//!   redelivery included, carries the row's key and one `Message-ID` (#239).
//! - **Idempotent creates** (#232): the same request twice is one row, before and after it was
//!   sent; a request rebuilt with other times is the same mail and keeps the first schedule; a
//!   different content under a taken key is a conflict, field by field; keys compare
//!   byte for byte; a retry after a lost insert response finds the row; concurrent creates of one
//!   request queue exactly one row.
//! - **Injected clock**: a row is due exactly at `next_attempt_at` and a processing row can be
//!   taken over exactly the takeover window (`processing_stale`) after its claim, each a tick either side.
//! - **Claim time** (#239): a claim delayed by a lock wait records its claim time and deadline
//!   from after the lock, and a claim whose window left cannot cover the send timeout is
//!   released unsent; both driven by pause points in the claim.
//! - **Claim fencing** (#204): a claimant whose row was taken over cannot mark it sent, retry or
//!   failed, and a row retried after a dispatcher listed it is not claimed from that listing,
//!   which would deliver it with a stale attempt count. (Fencing rejects a stale claim's outcome;
//!   it cannot recall a delivery that claim already started.) Interleavings are driven by the
//!   injected clock and `Notify` hand-offs between two dispatch passes, never by sleeps.
//! - **Returned rows** (#211): what a create returns, and the claimed row delivery receives, is
//!   the stored row, and a failure after the insert cannot report a queued mail as failed. A
//!   timestamp inside a leap second is refused in a request, and a clock reading never falls
//!   inside one.
//! - **Backward clock** (#219): a dispatch clock stepping back an hour claims nothing early and
//!   takes nothing over early; nothing panics or wraps.
//! - **Test-support reads**: `find` returns each row as a fresh read does in every dispatch
//!   state, and `find_latest` the newest row among some template codes, whatever its status.
//! - **Product failures**: a row the product's `deliver` cannot render (unknown code,
//!   undecodable payload) is retried unsent and then failed; a test sender's
//!   `SmtpFailure::refused` fails or retries the row as the server's refusal would.
//! - **Retention** (#749): `delete_expired` deletes only finished rows past the cutoff, in
//!   bounded batches, skipping a row another transaction holds.
//! - **Adoption**: the legacy `mail_outbox` table imported by `legacy::import()`.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
/// The row `id` as a [`MailOutboxEntry`], read with SQL on `db` (a connection the store never
/// used).
async fn fresh_entry<C: ConnectionTrait>(db: &C, id: i64) -> MailOutboxEntry {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT template_code, to_address, to_name, payload_json, status, attempt_count, \
                 next_attempt_at, processing_started_at, sent_at, last_error, created_at, \
                 updated_at, idempotency_key, claimed_by, claim_stale_at FROM {TABLE} \
                 WHERE id = {id}"
            ),
        ))
        .await
        .expect("row query")
        .expect("row");
    let template_code: String = row.try_get_by_index(0).expect("template_code");
    let payload_json: String = row.try_get_by_index(3).expect("payload_json");
    let status: String = row.try_get_by_index(4).expect("status");
    let idempotency_key: String = row.try_get_by_index(12).expect("idempotency_key");
    let claimed_by: Option<String> = row.try_get_by_index(13).expect("claimed_by");
    MailOutboxEntry {
        id,
        idempotency_key: IdempotencyKey::parse(&idempotency_key).expect("stored key"),
        template_code: MailTemplateCode::parse(&template_code).expect("stored code"),
        to_address: row.try_get_by_index(1).expect("to_address"),
        to_name: row.try_get_by_index(2).expect("to_name"),
        payload_json: StoredMailPayload::from(payload_json),
        status: match status.as_str() {
            "pending" => MailOutboxStatus::Pending,
            "processing" => MailOutboxStatus::Processing,
            "retry" => MailOutboxStatus::Retry,
            "sent" => MailOutboxStatus::Sent,
            "failed" => MailOutboxStatus::Failed,
            "superseded" => MailOutboxStatus::Superseded,
            other => panic!("unknown status {other}"),
        },
        attempt_count: row.try_get_by_index(5).expect("attempt_count"),
        next_attempt_at: row.try_get_by_index(6).expect("next_attempt_at"),
        processing_started_at: row.try_get_by_index(7).expect("processing_started_at"),
        sent_at: row.try_get_by_index(8).expect("sent_at"),
        last_error: row.try_get_by_index(9).expect("last_error"),
        created_at: row.try_get_by_index(10).expect("created_at"),
        updated_at: row.try_get_by_index(11).expect("updated_at"),
        claimed_by: claimed_by
            .map(|id| aster_forge_utils::id::RuntimeId::parse(&id).expect("stored runtime id")),
        claim_stale_at: row.try_get_by_index(14).expect("claim_stale_at"),
    }
}

/// The columns the fencing tests compare, read with SQL.
#[derive(Debug, PartialEq, Eq)]
struct StoredRow {
    status: String,
    attempt_count: i32,
    processing_started_at: Option<DateTime<Utc>>,
    payload_json: String,
}

async fn stored_row(db: &DatabaseConnection, id: i64) -> StoredRow {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT status, attempt_count, processing_started_at, payload_json FROM {TABLE} \
                 WHERE id = {id}"
            ),
        ))
        .await
        .expect("row query")
        .expect("row");
    StoredRow {
        status: row.try_get_by_index(0).expect("status"),
        attempt_count: row.try_get_by_index(1).expect("attempt_count"),
        processing_started_at: row.try_get_by_index(2).expect("processing_started_at"),
        payload_json: row.try_get_by_index(3).expect("payload_json"),
    }
}

mod common;

use aster_forge_db::schema::{
    ForgeReady, ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::transaction;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_mail::testing::MemoryMailSender;
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, DOMAIN, DispatchStats,
    MAIL_OUTBOX_PAYLOAD_MAX_BYTES, MAIL_OUTBOX_TAKEOVER_MARGIN, MailDeliveryError, MailMessage,
    MailOutboxConsumer, MailOutboxCreate, MailOutboxCreateOutcome, MailOutboxDelivery,
    MailOutboxDispatchConfig, MailOutboxDispatchContext, MailOutboxEntry, MailOutboxField,
    MailOutboxFieldProblem, MailOutboxHandler, MailOutboxRetryPolicy, MailOutboxStatus,
    MailOutboxStore, MailOutboxStoreError, MailOutboxWake, MailRuntimeSettings, MailSendResult,
    MailSendTimeout, MailSender, MailSupersede, MailTemplateCode, RenderedMail, StoredMailPayload,
    legacy, mail_idempotency_key, migrations,
};
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use aster_forge_utils::time::{ManualClock, TimeSource, TimestampProblem};
use chrono::{DateTime, Duration, Utc};
use common::{Backend, NoProduct, at, lock, migrate_mail, second_connection, wake};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::Notify;

const TABLE: &str = "aster_forge_mail_outbox";

/// A runtime instance id, as a product generates its process's id once at startup.
fn instance() -> aster_forge_utils::id::RuntimeId {
    aster_forge_utils::id::RuntimeId::generate()
}

/// A fresh idempotency key: every call queues its own row.
fn fresh_key() -> IdempotencyKey {
    IdempotencyKey::parse(&uuid::Uuid::new_v4().to_string()).expect("a UUID is a valid key")
}

/// A request to `to_address` with a fresh key; the store stamps its times from its clock.
fn request(to_address: &str) -> MailOutboxCreate {
    MailOutboxCreate {
        idempotency_key: fresh_key().into_string(),
        template_code: MailTemplateCode::new("login_email_code"),
        to_address: to_address.to_owned(),
        to_name: Some("Operator".to_owned()),
        payload_json: StoredMailPayload::from(r#"{"code":"123456"}"#.to_owned()),
        supersede: MailSupersede::Never,
    }
}

/// Enqueues `request` on `db` in a transaction of its own, with a wake no runner listens to.
async fn enqueue(
    store: &MailOutboxStore,
    db: &DatabaseConnection,
    request: MailOutboxCreate,
) -> Result<MailOutboxCreateOutcome, MailOutboxStoreError> {
    transaction::with_transaction(db, async |txn| {
        store.create_in(txn, request, &mut wake()).await
    })
    .await
}

/// Unwraps the entry of an outcome that must have queued a new row.
trait Created {
    fn created(self) -> MailOutboxEntry;
}

impl Created for MailOutboxCreateOutcome {
    fn created(self) -> MailOutboxEntry {
        match self {
            MailOutboxCreateOutcome::Created(entry) => entry,
            MailOutboxCreateOutcome::AlreadyPresent(entry) => {
                panic!("expected a new row, the key was taken by row {}", entry.id)
            }
        }
    }
}

fn long(prefix: &str, length: usize) -> String {
    let mut value = prefix.to_owned();
    while value.len() < length {
        value.push('x');
    }
    value
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("table check")
}

async fn count_rows<C: ConnectionTrait>(db: &C, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get_by_index::<i64>(0)
    .expect("count value")
}

// --- Startup contract -------------------------------------------------------------------------

// --- Facade -----------------------------------------------------------------------------------

// --- Idempotent creates (#232) ------------------------------------------------------------------

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::parse(value).expect("a valid key")
}

/// The smallest step every backend stores: a microsecond.
const TICK: Duration = Duration::microseconds(1);

/// An instant with all six fractional digits set, so every backend keeps it exactly.
fn instant() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-03T10:00:00.123456Z")
        .expect("instant")
        .with_timezone(&Utc)
}

fn threshold_config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy"),
    )
    .expect("valid dispatch config")
}

/// The takeover window of a pass through the tests' sender ([`memory_sender`]).
/// What a claim must have left of its window right before its send (the send timeout, the
/// `mark_sent` retries and half the margin): the window minus the other half of the margin.
fn send_budget() -> Duration {
    takeover_window() - Duration::from_std(MAIL_OUTBOX_TAKEOVER_MARGIN / 2).expect("a margin")
}

fn takeover_window() -> Duration {
    Duration::from_std(threshold_config().processing_stale(memory_sender().send_timeout()))
        .expect("a window")
}

fn mail_settings() -> MailRuntimeSettings {
    MailRuntimeSettings {
        smtp_host: "smtp.example.com".to_owned(),
        smtp_port: DEFAULT_MAIL_SMTP_PORT,
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "ops@example.com".to_owned(),
        from_name: "Aster Ops".to_owned(),
        security: DEFAULT_MAIL_SECURITY,
    }
}

/// The product side of a test pass: closures for the delivery and the two audits, through the
/// real [`MailOutboxConsumer`].
struct ClosureHandler<D, S, F, E> {
    sender: Arc<dyn MailSender>,
    deliver: D,
    on_sent: S,
    on_failed: F,
    error: std::marker::PhantomData<fn() -> E>,
}

impl<D, DF, S, SF, F, FF, E> MailOutboxHandler for ClosureHandler<D, S, F, E>
where
    D: Fn(Delivery) -> DF + Send + Sync,
    DF: Future<Output = Result<(), E>> + Send,
    S: Fn(MailOutboxDispatchContext, i32, String) -> SF + Send + Sync,
    SF: Future<Output = ()> + Send,
    F: Fn(MailOutboxDispatchContext, i32, String) -> FF + Send + Sync,
    FF: Future<Output = ()> + Send,
    E: std::error::Error + Send + Sync + 'static,
{
    type Error = E;

    fn sender(&self) -> Arc<dyn MailSender> {
        Arc::clone(&self.sender)
    }

    fn deliver(&self, delivery: Delivery) -> impl Future<Output = Result<(), E>> + Send {
        (self.deliver)(delivery)
    }

    fn on_sent(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        subject: String,
    ) -> impl Future<Output = ()> + Send {
        (self.on_sent)(context, attempt_count, subject)
    }

    fn on_failed(
        &self,
        context: MailOutboxDispatchContext,
        attempt_count: i32,
        error_message: String,
    ) -> impl Future<Output = ()> + Send {
        (self.on_failed)(context, attempt_count, error_message)
    }
}

/// One deterministic pass of the real dispatcher over `self`
/// ([`MailOutboxConsumer::dispatch_pass`]), with closures for the product side.
trait DispatchPass {
    async fn dispatch_due<D, DF, S, SF, F, FF, E>(
        &self,
        config: &MailOutboxDispatchConfig,
        sender: &Arc<dyn MailSender>,
        deliver: D,
        on_sent: S,
        on_failed: F,
    ) -> Result<DispatchStats, E>
    where
        D: Fn(Delivery) -> DF + Send + Sync,
        DF: Future<Output = Result<(), E>> + Send,
        S: Fn(MailOutboxDispatchContext, i32, String) -> SF + Send + Sync,
        SF: Future<Output = ()> + Send,
        F: Fn(MailOutboxDispatchContext, i32, String) -> FF + Send + Sync,
        FF: Future<Output = ()> + Send,
        E: From<MailOutboxStoreError> + std::error::Error + Send + Sync + 'static;
}

impl DispatchPass for MailOutboxStore {
    async fn dispatch_due<D, DF, S, SF, F, FF, E>(
        &self,
        config: &MailOutboxDispatchConfig,
        sender: &Arc<dyn MailSender>,
        deliver: D,
        on_sent: S,
        on_failed: F,
    ) -> Result<DispatchStats, E>
    where
        D: Fn(Delivery) -> DF + Send + Sync,
        DF: Future<Output = Result<(), E>> + Send,
        S: Fn(MailOutboxDispatchContext, i32, String) -> SF + Send + Sync,
        SF: Future<Output = ()> + Send,
        F: Fn(MailOutboxDispatchContext, i32, String) -> FF + Send + Sync,
        FF: Future<Output = ()> + Send,
        E: From<MailOutboxStoreError> + std::error::Error + Send + Sync + 'static,
    {
        let handler = ClosureHandler {
            sender: Arc::clone(sender),
            deliver,
            on_sent,
            on_failed,
            error: std::marker::PhantomData::<fn() -> E>,
        };
        MailOutboxConsumer::new(self.clone(), config.clone(), handler)
            .dispatch_pass()
            .await
            .map_err(E::from)
    }
}

/// What `deliver` receives from a pass.
type Delivery = MailOutboxDelivery<MailOutboxEntry>;

/// Sends `delivery` with a fixed rendering through the pass's sender.
async fn send(delivery: Delivery) -> Result<(), TestDispatchError> {
    delivery
        .send(
            &mail_settings(),
            RenderedMail {
                subject: "Subject".to_owned(),
                text_body: "Text".to_owned(),
                html_body: "<p>Text</p>".to_owned(),
            },
        )
        .await
        .map_err(TestDispatchError::Send)
}

/// A sender with its own send timeout over a memory sender. Its first `fail_after_accepting`
/// sends capture the message and then fail, like an SMTP server that accepted the message while
/// the client never got the reply (RFC 5321 §4.5.3.2.6).
struct TestSender {
    timeout: MailSendTimeout,
    inner: MemoryMailSender,
    fail_after_accepting: std::sync::Mutex<usize>,
}

#[async_trait::async_trait]
impl MailSender for TestSender {
    async fn send(&self, message: MailMessage) -> MailSendResult<()> {
        self.inner.send(message).await?;
        let failing = {
            let mut left = self
                .fail_after_accepting
                .lock()
                .expect("the failure budget");
            let failing = *left > 0;
            *left = left.saturating_sub(1);
            failing
        };
        if failing {
            // The server accepted the mail but its reply was lost: a send timeout.
            return Err(MailDeliveryError::TimedOut {
                timeout: self.timeout,
            });
        }
        Ok(())
    }

    fn send_timeout(&self) -> MailSendTimeout {
        self.timeout
    }
}

/// A sender for the tests and the list its memory sender fills. It dereferences to the
/// `Arc<dyn MailSender>` the code under test takes; [`captured`] reads the list.
struct Mailbox {
    sender: Arc<dyn MailSender>,
    memory: MemoryMailSender,
}

impl std::ops::Deref for Mailbox {
    type Target = Arc<dyn MailSender>;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

/// A memory sender.
fn memory_sender() -> Mailbox {
    let memory = MemoryMailSender::default();
    Mailbox {
        sender: memory.sender(),
        memory,
    }
}

fn test_sender(timeout: std::time::Duration, fail_after_accepting: usize) -> Mailbox {
    let memory = MemoryMailSender::default();
    Mailbox {
        sender: Arc::new(TestSender {
            timeout: MailSendTimeout::new(timeout).expect("a valid send timeout"),
            inner: memory.clone(),
            fail_after_accepting: std::sync::Mutex::new(fail_after_accepting),
        }),
        memory,
    }
}

/// Every message a [`test_sender`] or [`memory_sender`] captured, failed sends included: the one
/// read of captured messages in these tests.
fn captured(sender: &Mailbox) -> Vec<MailMessage> {
    sender.memory.messages()
}

/// The mail set migrated, its stores reading `clock` (#286).
async fn ready_at(db: &DatabaseConnection, clock: &ManualClock) -> ForgeReady {
    migrate_mail(
        db,
        aster_forge_db::clock::Clock::new(Arc::new(clock.clone())),
    )
    .await
    .expect("migrate")
}

/// Another dispatcher on the same database, with its own clock reading `at`.
async fn dispatcher(db: &DatabaseConnection, at: DateTime<Utc>) -> (MailOutboxStore, ManualClock) {
    let clock = ManualClock::new(at);
    let store = MailOutboxStore::connect(&ready_at(db, &clock).await, instance()).expect("store");
    (store, clock)
}

/// `store` with its clock `clock` set to `at`: `at_time(&store, &clock, at).dispatch_due(…)` is
/// one pass at `at`.
fn at_time<'s>(
    store: &'s MailOutboxStore,
    clock: &ManualClock,
    at: DateTime<Utc>,
) -> &'s MailOutboxStore {
    clock.set(at);
    store
}

/// One pass at `at` that delivers successfully; returns how many rows it claimed.
async fn claimed_at(store: &MailOutboxStore, clock: &ManualClock, at: DateTime<Utc>) -> usize {
    claimed_through(store, clock, &memory_sender(), at).await
}

/// One pass at `at` through `sender` that delivers successfully; returns how many rows it
/// claimed.
async fn claimed_through(
    store: &MailOutboxStore,
    clock: &ManualClock,
    sender: &Arc<dyn MailSender>,
    at: DateTime<Utc>,
) -> usize {
    at_time(store, clock, at)
        .dispatch_due(
            &threshold_config(),
            sender,
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch")
        .claimed
}

// --- Claim time --------------------------------------------------------------------------------

// --- Claim fencing ----------------------------------------------------------------------------

// --- Returned rows ----------------------------------------------------------------------------

// --- Adoption of the legacy table -------------------------------------------------------------

// --- Backends -----------------------------------------------------------------------------------

/// The whole contract, in three parts, each boxed: in a debug build one function awaiting every
/// step keeps a stack slot per step in its poll frame, which overflowed the test thread's stack.
async fn contract(backend: Backend) {
    Box::pin(contract_store(backend)).await;
    Box::pin(contract_dispatch(backend)).await;
    Box::pin(contract_retention(backend)).await;
}

/// The store: readiness, creation, idempotency.
async fn contract_store(backend: Backend) {
    the_mail_set_makes_the_store_ready(backend).await;
    without_the_mail_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_mail_twice_is_refused(backend).await;
    unknown_mail_history_is_refused(backend).await;
    facade_round_trip(backend).await;
    invalid_requests_write_nothing(backend).await;
    create_in_follows_the_product_transaction(backend).await;
    wake::an_unarmed_wake_does_not_notify(backend).await;
    wake::a_committed_create_wakes_and_a_rollback_does_not(backend).await;
    wake::an_armed_wake_notifies_for_an_unknown_outcome(backend).await;
    wake::a_failed_create_does_not_arm_the_wake(backend).await;
    #[cfg(feature = "database-container-tests")]
    if matches!(backend, Backend::Postgres) {
        wake::an_unknown_commit_outcome_wakes(backend).await;
    }
    a_create_is_stamped_after_its_insert(backend).await;
    the_same_request_twice_is_one_row(backend).await;
    a_different_request_under_a_taken_key_conflicts(backend).await;
    a_request_rebuilt_at_another_time_is_already_present(backend).await;
    keys_differing_in_case_are_distinct(backend).await;
    a_retry_after_a_lost_response_finds_the_row(backend).await;
    a_create_cancelled_before_its_stamp_commits_an_epoch_row(backend).await;
    concurrent_creates_of_one_request_queue_one_row(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        a_retry_in_an_older_snapshot_finds_the_row(backend).await;
    }
}

/// Dispatch, claims, the consumer, clocks and the legacy import.
async fn contract_dispatch(backend: Backend) {
    dispatch_marks_sent_and_retry(backend).await;
    every_delivery_of_a_row_carries_its_message_id(backend).await;
    a_delivery_that_did_not_send_is_not_marked_sent(backend).await;
    a_product_template_code_round_trips(backend).await;
    a_stored_code_breaking_the_rules_fails_the_listing(backend).await;
    a_row_is_due_exactly_at_its_next_attempt(backend).await;
    a_processing_row_is_taken_over_exactly_when_stale(backend).await;
    a_takeover_waits_for_the_claimants_own_deadline(backend).await;
    a_delay_before_the_claim_shortens_its_window(backend).await;
    a_claim_without_a_send_and_its_marks_left_is_released_unsent(backend).await;
    consumer::an_enqueue_wakes_the_runner(backend).await;
    consumer::the_runner_sends_at_most_its_concurrency(backend).await;
    consumer::an_unstarted_claim_is_released(backend).await;
    consumer::a_release_after_a_takeover_writes_nothing(backend).await;
    consumer::a_mail_costs_a_claim_and_a_mark(backend).await;
    consumer::the_component_stops_claiming_then_drains_before_its_followers(backend).await;
    consumer::a_send_started_too_late_is_released_unsent(backend).await;
    consumer::a_failed_claim_releases_the_batch_claimed_so_far(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        consumer::two_dispatchers_claim_a_row_once(backend).await;
        consumer::a_claim_racing_a_mark_claims_nothing(backend).await;
    }
    for outcome in [
        FirstOutcome::Sent,
        FirstOutcome::Retry,
        FirstOutcome::Failed,
    ] {
        a_taken_over_claim_cannot_overwrite_the_takeover(backend, outcome).await;
    }
    a_retry_after_the_listing_does_not_lose_an_attempt(backend).await;
    returned_rows_equal_a_fresh_read(backend).await;
    leap_seconds_are_refused_or_held(backend).await;
    a_contract_breaking_clock_fails_the_dispatch(backend).await;
    a_clock_stepping_backwards_claims_and_takes_over_nothing_early(backend).await;
    a_failed_stamp_rolls_back_and_a_retry_queues_once(backend).await;
    test_support_reads_return_the_stored_rows(backend).await;
    a_row_the_product_cannot_render_is_retried_unsent(backend).await;
    a_test_refusal_decides_like_a_servers(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_moves_rows_and_ids(backend).await;
    adoption_refuses_a_taken_legacy_key(backend).await;
}

/// Retention, the upkeep and superseding.
async fn contract_retention(backend: Backend) {
    retention::retention_deletes_only_finished_rows_past_the_cutoff(backend).await;
    retention::retention_deletes_in_bounded_batches(backend).await;
    retention::retention_counts_from_when_a_row_finished(backend).await;
    upkeep::the_outbox_upkeep_deletes_finished_rows_past_the_retention(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        retention::retention_skips_a_held_row(backend).await;
        retention::retention_stops_at_a_batch_of_held_rows(backend).await;
    }
    supersede::an_enqueue_supersedes_the_unsent_mail_before_it(backend).await;
    supersede::a_mail_waiting_for_a_retry_is_superseded(backend).await;
    supersede::a_claimed_mail_is_not_superseded(backend).await;
    supersede::a_row_listed_before_it_was_superseded_is_not_claimed(backend).await;
    supersede::a_retry_with_the_same_key_supersedes_nothing(backend).await;
    supersede::a_superseding_mail_needs_an_address_that_normalizes(backend).await;
    supersede::the_dispatch_context_carries_the_idempotency_key(backend).await;
}

#[tokio::test]
async fn sqlite_mail_outbox_table() {
    contract(Backend::Sqlite).await;
    #[expect(
        clippy::large_futures,
        reason = "the test joins two whole dispatch passes on purpose, two instances racing for one row, so its future holds two dispatch futures at once"
    )]
    a_takeover_records_the_new_claimant(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_mail_outbox_table() {
    contract(Backend::Postgres).await;
    #[expect(
        clippy::large_futures,
        reason = "the test joins two whole dispatch passes on purpose, two instances racing for one row, so its future holds two dispatch futures at once"
    )]
    a_takeover_records_the_new_claimant(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_mail_outbox_table() {
    contract(Backend::MySql).await;
    #[expect(
        clippy::large_futures,
        reason = "the test joins two whole dispatch passes on purpose, two instances racing for one row, so its future holds two dispatch futures at once"
    )]
    a_takeover_records_the_new_claimant(Backend::MySql).await;
}

/// The store's domain is the set's: the one constant.
#[test]
fn the_store_and_the_set_share_the_domain() {
    assert_eq!(<MailOutboxStore as ForgeStore>::DOMAIN, DOMAIN);
    assert_eq!(migrations().domain(), &DOMAIN);
}

/// The mail key helper composes `<purpose>:<unique>` and enforces the same key rules as
/// `create_in`: both parts present, printable ASCII without space, and at most 191 bytes total.
#[test]
fn mail_idempotency_key_composes_and_validates() {
    assert_eq!(
        mail_idempotency_key("password_reset", "token-42").expect("a valid key"),
        "password_reset:token-42"
    );
    assert_eq!(
        mail_idempotency_key("", "token-42"),
        Err(IdempotencyKeyError::Empty)
    );
    assert_eq!(
        mail_idempotency_key("password_reset", ""),
        Err(IdempotencyKeyError::Empty)
    );
    assert_eq!(
        mail_idempotency_key("password reset", "token-42"),
        Err(IdempotencyKeyError::InvalidCharacter)
    );
    assert_eq!(
        mail_idempotency_key("password_reset", "token 42"),
        Err(IdempotencyKeyError::InvalidCharacter)
    );
    assert_eq!(
        mail_idempotency_key("password_reset", "令牌"),
        Err(IdempotencyKeyError::InvalidCharacter)
    );
    // A colon in the purpose would make two different pairs share one key; the unique part may
    // contain colons, and splitting at the first colon still recovers the purpose.
    assert_eq!(
        mail_idempotency_key("invoice:created", "42"),
        Err(IdempotencyKeyError::InvalidCharacter)
    );
    assert_eq!(
        mail_idempotency_key("invoice", "created:42").expect("a valid key"),
        "invoice:created:42"
    );
    // `p:` is two bytes, so a 189-byte unique fits at 191 and 190 goes one byte over.
    let at_limit = long("u", IdempotencyKey::MAX_BYTES - "p:".len());
    let composed = mail_idempotency_key("p", &at_limit).expect("191 bytes");
    assert_eq!(composed.len(), IdempotencyKey::MAX_BYTES);
    assert_eq!(
        mail_idempotency_key("p", &format!("{at_limit}u")),
        Err(IdempotencyKeyError::TooLong { max_bytes: 191 })
    );
}

/// The release schema snapshot of the outbox table (`schema/<backend>/aster_forge_mail_outbox.sql`,
/// #169): it matches what the set creates, and released entries never change. Regenerate with
/// `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let (current, current_db) = backend.open().await;
    let (released, released_db) = backend.open().await;
    aster_forge_db_migration::testing::assert_schema_snapshot(
        &current_db,
        &released_db,
        aster_forge_db_migration::ForgeMigrations::new(),
        [aster_forge_mail::migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current_db.close().await.expect("close");
    current.cleanup().await;
    released_db.close().await.expect("close");
    released.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_snapshot() {
    schema_snapshot(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_snapshot() {
    schema_snapshot(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_snapshot() {
    schema_snapshot(Backend::MySql).await;
}

#[path = "mail_outbox_table/adoption.rs"]
mod adoption;
#[path = "mail_outbox_table/claims.rs"]
mod claims;
#[path = "mail_outbox_table/clock.rs"]
mod clock;
#[path = "mail_outbox_table/consumer.rs"]
mod consumer;
#[path = "mail_outbox_table/delivery.rs"]
mod delivery;
#[path = "mail_outbox_table/facade.rs"]
mod facade;
#[path = "mail_outbox_table/failures.rs"]
mod failures;
#[path = "mail_outbox_table/idempotency.rs"]
mod idempotency;
#[path = "mail_outbox_table/reads.rs"]
mod reads;
#[path = "mail_outbox_table/retention.rs"]
mod retention;
#[path = "mail_outbox_table/startup.rs"]
mod startup;
#[path = "mail_outbox_table/supersede.rs"]
mod supersede;
#[path = "mail_outbox_table/takeovers.rs"]
mod takeovers;
#[path = "mail_outbox_table/upkeep.rs"]
mod upkeep;
#[path = "mail_outbox_table/wake.rs"]
mod wake;

use adoption::{
    TestDispatchError, adoption_moves_rows_and_ids, adoption_on_a_fresh_install,
    adoption_refuses_a_taken_legacy_key,
};
use claims::{
    a_claim_without_a_send_and_its_marks_left_is_released_unsent,
    a_delay_before_the_claim_shortens_its_window,
    a_processing_row_is_taken_over_exactly_when_stale, a_row_is_due_exactly_at_its_next_attempt,
    a_takeover_waits_for_the_claimants_own_deadline,
};
use clock::{
    a_clock_stepping_backwards_claims_and_takes_over_nothing_early,
    a_contract_breaking_clock_fails_the_dispatch,
    a_failed_stamp_rolls_back_and_a_retry_queues_once, leap_seconds_are_refused_or_held,
    returned_rows_equal_a_fresh_read,
};
use delivery::{
    a_delivery_that_did_not_send_is_not_marked_sent, a_product_template_code_round_trips,
    a_stored_code_breaking_the_rules_fails_the_listing, dispatch_marks_sent_and_retry,
    every_delivery_of_a_row_carries_its_message_id,
};
use facade::{
    a_create_is_stamped_after_its_insert, create_in_follows_the_product_transaction,
    facade_round_trip, invalid_requests_write_nothing,
};
use failures::{
    a_row_the_product_cannot_render_is_retried_unsent, a_test_refusal_decides_like_a_servers,
};
#[cfg(feature = "database-container-tests")]
use idempotency::a_retry_in_an_older_snapshot_finds_the_row;
use idempotency::{
    a_create_cancelled_before_its_stamp_commits_an_epoch_row,
    a_different_request_under_a_taken_key_conflicts,
    a_request_rebuilt_at_another_time_is_already_present,
    a_retry_after_a_lost_response_finds_the_row, concurrent_creates_of_one_request_queue_one_row,
    keys_differing_in_case_are_distinct, the_same_request_twice_is_one_row,
};
use reads::test_support_reads_return_the_stored_rows;
use startup::{
    a_dropped_column_fails_startup_with_that_column, extending_mail_twice_is_refused,
    the_mail_set_makes_the_store_ready, unknown_mail_history_is_refused,
    without_the_mail_set_the_table_is_missing,
};
use takeovers::{
    FirstOutcome, a_retry_after_the_listing_does_not_lose_an_attempt,
    a_taken_over_claim_cannot_overwrite_the_takeover, a_takeover_records_the_new_claimant,
};
