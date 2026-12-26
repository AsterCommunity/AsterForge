//! Store mechanics on `SQLite`, over the table the domain's migrations create: claiming, marking
//! and dispatching, which the public API reaches only through `dispatch_due`. The startup contract
//! and the facade run on every backend in `tests/mail_outbox_table.rs`.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};

use aster_forge_db::DbError;
use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::time::{LATEST_STORABLE, ManualClock, SystemClock, TimeSource as _};
use sea_orm::{ColumnTrait, ConnectOptions, Database, EntityTrait, QueryFilter, sea_query::Expr};
use sea_orm_migration::{MigrationTrait, MigratorTrait};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use super::claims::{claim_deadline, next_state_version};
use super::consumer::tests::DispatchPass as _;
use super::entity::Model;
use super::{
    ClaimFence, Column, Entity, MailOutboxCreate, MailOutboxCreateOutcome, MailOutboxEntry,
    MailOutboxField, MailOutboxFieldProblem, MailOutboxStore, MailOutboxStoreError,
};
use crate::outbox::{MailOutboxClaim, MailOutboxMark};
use crate::{
    DEFAULT_ERROR_MAX_LEN, DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailOutboxDispatchConfig,
    MailOutboxDispatchContext, MailOutboxRetryPolicy, MailOutboxStatus, MailRuntimeSettings,
    MailSupersede, MailTemplateCode, RenderedMail, StoredMailPayload,
};

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// A runtime instance id, as a product generates its process's id once at startup.
fn instance() -> aster_forge_utils::id::RuntimeId {
    aster_forge_utils::id::RuntimeId::generate()
}

/// A store and the clock it reads (#286), which a test sets per step; it starts at the system
/// time.
struct Clocked {
    store: MailOutboxStore,
    clock: ManualClock,
}

impl std::ops::Deref for Clocked {
    type Target = MailOutboxStore;

    fn deref(&self) -> &MailOutboxStore {
        &self.store
    }
}

impl Clocked {
    /// The time the test set on the store's clock.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reads the time it set on its own ManualClock"
    )]
    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// The store, its clock set to `now`.
    fn at(&self, now: DateTime<Utc>) -> &MailOutboxStore {
        self.clock.set(now);
        &self.store
    }
}

/// One in-memory `SQLite` database (a single connection, so every handle sees it) migrated by
/// this domain's entries, and the store connected from it.
async fn sqlite_store() -> Clocked {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options)
        .await
        .expect("sqlite memory database should connect");
    #[expect(
        clippy::disallowed_methods,
        reason = "the test clock starts at the wall-clock time, then the test moves it by hand"
    )]
    let clock = ManualClock::new(SystemClock.now());
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-mail-store-test"),
        aster_forge_db::clock::Clock::new(Arc::new(clock.clone())),
    )
    .await
    .expect("the mail migrations run");
    let store = MailOutboxStore::connect(&ready, instance()).expect("the store connects");
    Clocked { store, clock }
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

/// Enqueues `request` in a transaction of its own (`create_in` takes only a transaction).
async fn enqueue(
    store: &MailOutboxStore,
    request: MailOutboxCreate,
) -> Result<MailOutboxCreateOutcome, MailOutboxStoreError> {
    aster_forge_db::transaction::with_transaction(&store.db, async |txn| {
        store.create_in(txn, request).await
    })
    .await
}

/// A request with a fresh idempotency key, so every call queues its own row; the store stamps
/// its times.
fn create_request() -> MailOutboxCreate {
    MailOutboxCreate {
        idempotency_key: uuid::Uuid::new_v4().to_string(),
        template_code: MailTemplateCode::new("login_email_code"),
        to_address: "operator@example.com".to_string(),
        to_name: Some("Operator".to_string()),
        payload_json: StoredMailPayload::from("{\"code\":\"123456\"}".to_string()),
        supersede: MailSupersede::Never,
    }
}

#[tokio::test]
async fn mail_outbox_store_creates_and_counts_active_rows() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    let row = enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();

    assert_eq!(row.template_code.as_str(), "login_email_code");
    assert_eq!(row.status, MailOutboxStatus::Pending);
    assert_eq!(store.count_active().await.expect("count should query"), 1);
}

#[tokio::test]
async fn mail_outbox_store_rejects_invalid_create_values() {
    let store = sqlite_store().await;

    let error = enqueue(
        &store,
        MailOutboxCreate {
            to_address: " ".to_string(),
            ..create_request()
        },
    )
    .await
    .expect_err("blank recipient should be rejected");
    assert!(matches!(
        error,
        MailOutboxStoreError::InvalidEntry {
            field: MailOutboxField::RecipientAddress,
            problem: MailOutboxFieldProblem::Empty,
        }
    ));
    assert_eq!(
        error.to_string(),
        "mail outbox recipient address must not be empty"
    );
}

/// The request carries the idempotency key as text, and the store validates it: an empty, an
/// over-long, or a non-printable-ASCII key is refused before any statement, as
/// `InvalidIdempotencyKey` carrying the key rule; nothing is written and no row is queued.
#[tokio::test]
async fn mail_outbox_store_rejects_an_invalid_idempotency_key_before_writing() {
    use aster_forge_utils::idempotency_key::IdempotencyKeyError;
    let store = sqlite_store().await;

    let empty = enqueue(
        &store,
        MailOutboxCreate {
            idempotency_key: String::new(),
            ..create_request()
        },
    )
    .await
    .expect_err("empty key");
    assert!(
        matches!(
            empty,
            MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError::Empty)
        ),
        "{empty:?}"
    );
    let too_long = enqueue(
        &store,
        MailOutboxCreate {
            idempotency_key: "k".repeat(IdempotencyKey::MAX_BYTES + 1),
            ..create_request()
        },
    )
    .await
    .expect_err("over-long key");
    assert!(
        matches!(
            too_long,
            MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError::TooLong { max_bytes })
                if max_bytes == IdempotencyKey::MAX_BYTES
        ),
        "{too_long:?}"
    );
    let bad_char = enqueue(
        &store,
        MailOutboxCreate {
            idempotency_key: "has a space".to_owned(),
            ..create_request()
        },
    )
    .await
    .expect_err("non-printable key");
    assert!(
        matches!(
            bad_char,
            MailOutboxStoreError::InvalidIdempotencyKey(IdempotencyKeyError::InvalidCharacter)
        ),
        "{bad_char:?}"
    );
    assert_eq!(
        bad_char.to_string(),
        "the mail outbox idempotency key is invalid"
    );
    assert!(!bad_char.to_string().contains("has a space"));
    assert_eq!(store.count_active().await.expect("count"), 0);
    // The boundary key at the limit is accepted.
    let at_limit = MailOutboxCreate {
        idempotency_key: "k".repeat(IdempotencyKey::MAX_BYTES),
        ..create_request()
    };
    let created = enqueue(&store, at_limit)
        .await
        .expect("at-limit key")
        .created();
    assert_eq!(
        created.idempotency_key.as_str(),
        "k".repeat(IdempotencyKey::MAX_BYTES)
    );
}

/// Every field and problem, at the limit and one byte past it. The template code is valid by
/// construction (`outbox::tests::mail_template_code_length_boundaries`).
#[tokio::test]
async fn mail_outbox_store_reports_each_invalid_field_exactly() {
    let store = sqlite_store().await;
    let at_limit = |length: usize| "a".repeat(length);
    let cases = [
        (
            MailOutboxCreate {
                to_address: String::new(),
                ..create_request()
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::Empty,
        ),
        (
            MailOutboxCreate {
                to_address: at_limit(256),
                ..create_request()
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                to_name: Some(at_limit(256)),
                ..create_request()
            },
            MailOutboxField::RecipientName,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
    ];
    for (request, field, problem) in cases {
        let error = enqueue(&store, request).await.expect_err("invalid");
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem
            ),
            "{error:?}"
        );
    }
    assert_eq!(
        store.count_active().await.expect("count"),
        0,
        "nothing written"
    );
    for request in [
        MailOutboxCreate {
            to_address: at_limit(255),
            ..create_request()
        },
        MailOutboxCreate {
            to_name: Some(at_limit(255)),
            ..create_request()
        },
        MailOutboxCreate {
            to_name: Some(String::new()),
            ..create_request()
        },
    ] {
        enqueue(&store, request)
            .await
            .expect("at the limit")
            .created();
    }
    assert_eq!(
        MailOutboxStoreError::InvalidEntry {
            field: MailOutboxField::RecipientName,
            problem: MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        }
        .to_string(),
        "mail outbox recipient name must be at most 255 bytes"
    );
}

/// A database failure keeps Forge's classification as the source, and the display text names
/// the operation, not the driver message.
#[test]
fn database_errors_are_sources_not_display_text() {
    use std::error::Error as _;
    let error = MailOutboxStoreError::from(DbError::from(sea_orm::DbErr::Custom(
        "driver says no".to_owned(),
    )));
    assert_eq!(
        error.to_string(),
        "the mail outbox database operation failed"
    );
    assert!(matches!(error, MailOutboxStoreError::Database(_)));
    // The driver text stays inside the `DriverError`: not in `Debug`, nor in any source (#261).
    assert!(error.source().is_some());
    let shown = rendered(&error);
    assert!(!shown.contains("driver says no"), "{shown}");
}
/// The product error a dispatch pass returns in these tests: a store failure, or a delivery
/// failure carried as the `DbError` the delivery callback returns.
#[derive(Debug, thiserror::Error)]
enum DispatchError {
    #[error(transparent)]
    Store(#[from] MailOutboxStoreError),
    #[error(transparent)]
    Delivery(#[from] DbError),
    #[error(transparent)]
    Send(crate::MailDeliveryError),
}

fn dispatch_config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy"),
    )
    .expect("valid dispatch config")
}

/// Sends `delivery` with a fixed rendering (subject `Sent subject`) through the pass's sender.
async fn send(delivery: crate::MailOutboxDelivery<MailOutboxEntry>) -> Result<(), DispatchError> {
    delivery
        .send(
            &MailRuntimeSettings {
                smtp_host: "smtp.example.com".to_owned(),
                smtp_port: DEFAULT_MAIL_SMTP_PORT,
                smtp_username: String::new(),
                smtp_password: String::new(),
                from_address: "ops@example.com".to_owned(),
                from_name: String::new(),
                encryption_enabled: DEFAULT_MAIL_SECURITY,
            },
            RenderedMail {
                subject: "Sent subject".to_owned(),
                text_body: "Text".to_owned(),
                html_body: "<p>Text</p>".to_owned(),
            },
        )
        .await
        .map_err(DispatchError::Send)
}

/// The stored row.
async fn stored(store: &MailOutboxStore, id: i64) -> Model {
    Entity::find_by_id(id)
        .one(&store.db)
        .await
        .expect("the row should query")
        .expect("the row should exist")
}

/// The one claimable row at `now`.
async fn listed(store: &MailOutboxStore, now: DateTime<Utc>) -> Model {
    let mut rows = store
        .list_claimable(now, 10)
        .await
        .expect("claimable rows should query");
    assert_eq!(rows.len(), 1, "exactly one claimable row");
    rows.remove(0)
}

/// How long the claims of these tests hold.
const CLAIM_WINDOW: ChronoDuration = ChronoDuration::minutes(5);

/// [`CLAIM_WINDOW`] as the window a claim takes.
fn claim_window() -> std::time::Duration {
    CLAIM_WINDOW.to_std().expect("a positive window")
}

/// Claims `row` at `now` for [`CLAIM_WINDOW`], expecting the claim to succeed.
async fn claim(store: &Clocked, row: Model, now: DateTime<Utc>) -> (Model, ClaimFence) {
    let MailOutboxClaim { row, fence, .. } = store
        .at(now)
        .try_claim(row, claim_window())
        .await
        .expect("claim should query")
        .expect("the row should be claimed");
    (row, fence)
}

/// An instant every backend stores exactly (microseconds), so claimed and stored rows compare.
fn instant() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap() + ChronoDuration::microseconds(123_456)
}

/// A claim returns the row exactly as stored after the claim, and a second claim from the same
/// listing gets nothing.
/// Two new rows share `state_version = 0`: claiming one writes only that row, since the claim
/// matches the id as well as the version, and the other stays claimable from the same listing.
#[tokio::test]
async fn a_claim_writes_only_its_own_row() {
    let store = sqlite_store().await;
    let now = instant();
    for _ in 0..2 {
        let _created = enqueue(store.at(now), create_request())
            .await
            .expect("mail outbox row should insert")
            .created();
    }
    let mut rows = store
        .list_claimable(now, 10)
        .await
        .expect("claimable rows should query");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.state_version == 0));
    let second = rows.remove(1);
    let first = store
        .at(now)
        .try_claim(rows.remove(0), claim_window())
        .await
        .expect("the claim should query")
        .expect("the claim writes exactly its own row")
        .row;
    assert_eq!(
        stored(&store, second.id).await,
        second,
        "the other row is untouched"
    );
    let (other, _) = claim(&store, second, now).await;
    assert_ne!(other.id, first.id);
}

#[tokio::test]
async fn a_claim_returns_the_row_as_claimed_once() {
    let store = sqlite_store().await;
    let now = instant();
    let row = enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    let snapshot = listed(&store, now).await;
    assert_eq!(snapshot.state_version, 0, "a new row");

    let (claimed, fence) = claim(&store, snapshot.clone(), now).await;
    assert_eq!(
        claimed,
        stored(&store, row.id).await,
        "the claimed row is the stored row"
    );
    assert_eq!(claimed.status, MailOutboxStatus::Processing);
    assert_eq!(claimed.processing_started_at, Some(now));
    assert_eq!(claimed.claim_stale_at, Some(now + CLAIM_WINDOW));
    assert_eq!(claimed.state_version, 1);
    assert_eq!(
        fence,
        ClaimFence {
            id: row.id,
            state_version: 1
        }
    );

    assert!(
        store
            .at(now)
            .try_claim(snapshot, claim_window())
            .await
            .expect("duplicate claim should query")
            .is_none(),
        "the same listing claims once"
    );
    assert!(
        store
            .list_claimable(now + ChronoDuration::seconds(1), 10)
            .await
            .expect("claimable rows should query")
            .is_empty(),
        "a fresh claim is not claimable"
    );
}

/// A row that another dispatcher claimed and scheduled for an immediate retry after this
/// listing is claimable again, but not from the stale listing: its claim would carry the old
/// `attempt_count`.
#[tokio::test]
async fn a_row_changed_since_listing_is_not_claimed_from_that_listing() {
    let store = sqlite_store().await;
    let now = instant();
    let row = enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    let stale_listing = listed(&store, now).await;

    let (_, other) = claim(&store, stale_listing.clone(), now).await;
    assert_eq!(
        store
            .mark_retry(other, 1, now, now, "smtp down")
            .await
            .expect("retry should query"),
        MailOutboxMark::Applied
    );
    let current = listed(&store, now).await;
    assert_eq!(
        (current.status, current.attempt_count),
        (MailOutboxStatus::Retry, 1),
        "due again"
    );

    assert!(
        store
            .at(now)
            .try_claim(stale_listing, claim_window())
            .await
            .expect("claim should query")
            .is_none(),
        "the stale listing does not claim"
    );
    assert_eq!(stored(&store, row.id).await, current, "nothing written");
    let (claimed, _) = claim(&store, current, now).await;
    assert_eq!(claimed.attempt_count, 1, "the current listing claims");
}

/// A processing row is listed again exactly at its claim's deadline, not a microsecond before.
#[tokio::test]
async fn a_processing_row_is_listed_again_at_its_claim_deadline() {
    let store = sqlite_store().await;
    let now = instant();
    enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    claim(&store, listed(&store, now).await, now).await;

    let deadline = now + CLAIM_WINDOW;
    let store = &store;
    let listed_at = |at| async move {
        store
            .list_claimable(at, 10)
            .await
            .expect("claimable rows should query")
            .len()
    };
    assert_eq!(listed_at(now).await, 0, "a fresh claim");
    assert_eq!(
        listed_at(deadline - ChronoDuration::microseconds(1)).await,
        0,
        "a microsecond before the deadline"
    );
    assert_eq!(listed_at(deadline).await, 1, "exactly at the deadline");
}

/// The deadline is the claim time plus the window at microsecond precision, and a window past
/// what every backend stores is capped at [`LATEST_STORABLE`] instead of failing the claim.
#[test]
fn a_claim_deadline_is_stored_precision_and_capped() {
    let now = instant();
    assert_eq!(
        claim_deadline(now, std::time::Duration::from_nanos(1_500)),
        now + ChronoDuration::microseconds(1),
        "truncated to microseconds"
    );
    let latest = Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).unwrap()
        + ChronoDuration::microseconds(499_999);
    assert_eq!(latest, LATEST_STORABLE);
    assert_eq!(
        claim_deadline(now, std::time::Duration::MAX),
        latest,
        "a window chrono cannot represent"
    );
    assert_eq!(
        claim_deadline(now, std::time::Duration::from_hours(400 * 365 * 24 * 25)),
        latest,
        "a deadline past year 9999"
    );
    // A clock reading held at the end of a leap-second day: its deadline is stored like any
    // reading, never inside the leap second.
    let held = Utc.with_ymd_and_hms(2016, 12, 31, 23, 59, 59).unwrap()
        + ChronoDuration::microseconds(999_999);
    let deadline = claim_deadline(held, std::time::Duration::from_micros(1));
    assert_eq!(
        deadline,
        Utc.with_ymd_and_hms(2017, 1, 1, 0, 0, 0).unwrap(),
        "the next stored microsecond"
    );
    assert!(deadline.timestamp_subsec_nanos() < 1_000_000_000);
}

/// Releasing an unstarted claim applies once: the row is due again at the release, its claim
/// cleared and its version moved on, and a second release with the same fence is a lost claim
/// that writes nothing.
#[tokio::test]
async fn an_unstarted_claim_is_released_once() {
    let store = sqlite_store().await;
    let now = instant();
    let row = enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    let (_, fence) = claim(&store, listed(&store, now).await, now).await;

    let later = now + ChronoDuration::seconds(5);
    assert_eq!(
        store
            .at(later)
            .release_unstarted(fence)
            .await
            .expect("release should query"),
        MailOutboxMark::Applied
    );
    let released = stored(&store, row.id).await;
    assert_eq!(
        (
            released.status,
            released.attempt_count,
            released.next_attempt_at,
            released.processing_started_at,
            released.claim_stale_at,
            released.state_version,
        ),
        (MailOutboxStatus::Retry, 0, later, None, None, 2)
    );
    assert_eq!(
        store
            .at(later)
            .release_unstarted(fence)
            .await
            .expect("second release should query"),
        MailOutboxMark::ClaimLost
    );
    assert_eq!(stored(&store, row.id).await, released, "nothing written");
}

/// After a takeover, every mark of the first claim writes nothing and reports the lost claim;
/// the takeover's own marks apply. A stale `mark_failed` must not clear the payload the takeover
/// is delivering.
#[tokio::test]
async fn a_taken_over_claim_cannot_mark_the_row() {
    let store = sqlite_store().await;
    let now = instant();
    let row = enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    let (_, first) = claim(&store, listed(&store, now).await, now).await;

    let later = now + ChronoDuration::minutes(10);
    let (taken_over, second) = claim(&store, listed(&store, later).await, later).await;
    assert_eq!(second.state_version, 2);
    assert_eq!(taken_over.processing_started_at, Some(later));

    assert_eq!(
        store
            .mark_sent(first, later)
            .await
            .expect("mark sent should query"),
        MailOutboxMark::ClaimLost
    );
    assert_eq!(
        store
            .mark_retry(first, 1, later, later, "stale")
            .await
            .expect("mark retry should query"),
        MailOutboxMark::ClaimLost
    );
    assert_eq!(
        store
            .mark_failed(first, 1, later, "stale")
            .await
            .expect("mark failed should query"),
        MailOutboxMark::ClaimLost
    );
    assert_eq!(
        store
            .at(later)
            .release_unstarted(first)
            .await
            .expect("release should query"),
        MailOutboxMark::ClaimLost
    );
    assert_eq!(
        stored(&store, row.id).await,
        taken_over,
        "the takeover's row is untouched, payload included"
    );

    assert_eq!(
        store
            .mark_sent(second, later)
            .await
            .expect("mark sent should query"),
        MailOutboxMark::Applied
    );
    let sent = stored(&store, row.id).await;
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(sent.payload_json.as_ref(), StoredMailPayload::CLEARED_JSON);
    assert_eq!(sent.state_version, 3);
    assert_eq!(
        store
            .mark_sent(second, later)
            .await
            .expect("a repeated mark should query"),
        MailOutboxMark::ClaimLost,
        "a mark ends its claim: a repeat (a retry after a lost acknowledgement) writes nothing"
    );
}

/// Each mark writes its state and moves the version on, so it ends the claim.
#[tokio::test]
async fn each_mark_writes_its_state_and_ends_the_claim() {
    let store = sqlite_store().await;
    let now = instant();
    let row = enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();

    let (_, fence) = claim(&store, listed(&store, now).await, now).await;
    let retry_at = now + ChronoDuration::seconds(5);
    assert_eq!(
        store
            .mark_retry(fence, 1, now, retry_at, "smtp down")
            .await
            .expect("retry should query"),
        MailOutboxMark::Applied
    );
    let retry = stored(&store, row.id).await;
    assert_eq!(retry.status, MailOutboxStatus::Retry);
    assert_eq!(retry.attempt_count, 1);
    assert_eq!(retry.next_attempt_at, retry_at);
    assert_eq!(retry.processing_started_at, None);
    assert_eq!(retry.last_error.as_deref(), Some("smtp down"));
    assert_eq!(retry.state_version, 2);
    assert_eq!(
        store
            .mark_failed(fence, 2, now, "late")
            .await
            .expect("failed should query"),
        MailOutboxMark::ClaimLost,
        "the retry ended the claim"
    );

    let (_, fence) = claim(&store, listed(&store, retry_at).await, retry_at).await;
    assert_eq!(
        store
            .mark_failed(fence, 2, retry_at, "permanent")
            .await
            .expect("failed should query"),
        MailOutboxMark::Applied
    );
    let failed = stored(&store, row.id).await;
    assert_eq!(failed.status, MailOutboxStatus::Failed);
    assert_eq!(failed.attempt_count, 2);
    assert_eq!(failed.last_error.as_deref(), Some("permanent"));
    assert_eq!(
        failed.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
    assert_eq!(failed.state_version, 4);
    assert_eq!(store.count_active().await.expect("count should query"), 0);
}

/// The version wraps at `i64::MAX`: a fence needs only to differ from the versions before it.
#[tokio::test]
async fn the_state_version_wraps_at_its_maximum() {
    assert_eq!(next_state_version(i64::MAX), i64::MIN);
    assert_eq!(next_state_version(-1), 0);

    let store = sqlite_store().await;
    let now = instant();
    let row = enqueue(store.at(now), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: sets one outbox row's state version outside the store"
    )]
    Entity::update_many()
        .col_expr(Column::StateVersion, Expr::value(i64::MAX))
        .filter(Column::Id.eq(row.id))
        .exec(&store.db)
        .await
        .expect("set the version");
    let (claimed, fence) = claim(&store, listed(&store, now).await, now).await;
    assert_eq!(claimed.state_version, i64::MIN);
    assert_eq!(
        store
            .mark_sent(fence, now)
            .await
            .expect("mark sent should query"),
        MailOutboxMark::Applied
    );
    assert_eq!(stored(&store, row.id).await.state_version, i64::MIN + 1);
}

#[tokio::test]
async fn mail_outbox_store_dispatch_due_marks_sent_and_reports_context() {
    let store = sqlite_store().await;
    let now = store.now();
    let row = enqueue(store.at(now - ChronoDuration::seconds(5)), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    let config = dispatch_config();
    let mailbox = crate::testing::MemoryMailSender::default();
    let sender = mailbox.sender();
    let delivered_payload_len = Arc::new(AtomicUsize::new(0));
    let delivered_payload_len_for_deliver = delivered_payload_len.clone();
    let sent_context = Arc::new(Mutex::new(None::<(MailOutboxDispatchContext, String)>));
    let sent_context_for_hook = sent_context.clone();

    // The pass runs at `now`, five seconds after the row is due, whatever the run's speed.
    let stats = store
        .at(now)
        .dispatch_due(
            &config,
            &sender,
            move |delivery| {
                let delivered_payload_len = delivered_payload_len_for_deliver.clone();
                async move {
                    delivered_payload_len
                        .store(delivery.row().payload_json.as_ref().len(), Ordering::SeqCst);
                    send(delivery).await
                }
            },
            move |context, _attempt_count, subject| {
                let sent_context = sent_context_for_hook.clone();
                async move {
                    *sent_context
                        .lock()
                        .expect("sent context mutex should not be poisoned") =
                        Some((context, subject));
                }
            },
            |_context, _attempt_count, _error_message| async {},
        )
        .await
        .expect("dispatch should succeed");

    assert_eq!(stats.sent, 1);
    assert_eq!(stats.claimed, 1);
    assert_eq!(
        delivered_payload_len.load(Ordering::SeqCst),
        "{\"code\":\"123456\"}".len()
    );
    let (context, subject) = sent_context
        .lock()
        .expect("sent context mutex should not be poisoned")
        .clone()
        .expect("sent hook should receive context");
    assert_eq!(context.id, row.id);
    assert_eq!(context.to_name.as_deref(), Some("Operator"));
    assert_eq!(subject, "Sent subject", "on_sent receives the sent subject");
    let message = mailbox.last_message().expect("the delivery sent a message");
    assert_eq!(message.to.address, row.to_address);
    assert_eq!(message.to.display_name.as_deref(), Some("Operator"));

    let stored = Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .expect("sent row should query")
        .expect("sent row should exist");
    assert_eq!(stored.status, MailOutboxStatus::Sent);
    assert_eq!(
        stored.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
}

#[tokio::test]
async fn mail_outbox_store_dispatch_due_retries_delivery_errors() {
    let store = sqlite_store().await;
    let now = store.now();
    let row = enqueue(store.at(now - ChronoDuration::seconds(5)), create_request())
        .await
        .expect("mail outbox row should insert")
        .created();
    let config = dispatch_config();

    let stats = store
        .at(now)
        .dispatch_due(
            &config,
            &crate::testing::MemoryMailSender::default().sender(),
            |_delivery| async {
                Err::<(), DispatchError>(
                    DbError::from(sea_orm::DbErr::Custom("smtp down".to_owned())).into(),
                )
            },
            |_context, _attempt_count, _subject| async {},
            |_context, _attempt_count, _error_message| async {},
        )
        .await
        .expect("dispatch should handle delivery failure as retry state");

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 1);
    let stored = Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .expect("retry row should query")
        .expect("retry row should exist");
    assert_eq!(stored.status, MailOutboxStatus::Retry);
    assert_eq!(stored.attempt_count, 1);
    // The product's own error is logged, never stored: the row keeps the fixed description.
    assert_eq!(
        stored.last_error.as_deref(),
        Some(crate::MailDeliveryError::NotSent.to_string().as_str())
    );
}

/// Everything the error prints: its `Debug` and the `Display` of every error in its chain.
fn rendered(error: &(dyn std::error::Error + 'static)) -> String {
    let mut shown = format!("{error:?}");
    let mut next = Some(error);
    while let Some(error) = next {
        shown.push('\n');
        shown.push_str(&error.to_string());
        next = error.source();
    }
    shown
}

/// A supersede is traced at DEBUG with the new row's id and the count, never the recipient
/// (#149); an enqueue that supersedes nothing logs nothing.
#[tokio::test]
async fn a_supersede_is_traced_without_the_address() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let store = sqlite_store().await;
    let mail_events = |logs: &CapturedLogs| {
        logs.events()
            .into_iter()
            .filter(|event| event.target.starts_with("aster_forge_mail"))
            .collect::<Vec<_>>()
    };
    let superseding = || MailOutboxCreate {
        to_address: "ada.lovelace@example.com".to_string(),
        supersede: MailSupersede::Unsent,
        ..create_request()
    };
    let quiet = CapturedLogs::new();
    quiet
        .capture_future(enqueue(&store, superseding()))
        .await
        .expect("first")
        .created();
    assert_eq!(
        mail_events(&quiet),
        [],
        "nothing superseded, nothing logged"
    );

    let logs = CapturedLogs::new();
    let newer = logs
        .capture_future(enqueue(&store, superseding()))
        .await
        .expect("newer")
        .created();
    let events = mail_events(&logs);
    assert_eq!(events.len(), 1, "{}", logs.text());
    let event = &events[0];
    assert_eq!(
        (
            event.level,
            event.message.as_str(),
            event.field("mail_outbox_id"),
            event.field("superseded"),
        ),
        (
            Level::Debug,
            "an enqueued mail superseded unsent mail outbox rows",
            Some(newer.id.to_string().as_str()),
            Some("1"),
        )
    );
    assert!(!logs.text().contains("lovelace"), "{}", logs.text());
}
