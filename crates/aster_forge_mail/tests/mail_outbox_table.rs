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
//! - **Adoption**: the legacy `mail_outbox` table imported by `legacy::import()`.

use aster_forge_db::ExecuteSql as _;
mod common;

use aster_forge_db::schema::{
    ForgeReady, ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::transaction;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, DOMAIN, DispatchStats,
    MailDeliveryError, MailMessage, MailOutboxCreate, MailOutboxCreateOutcome, MailOutboxDelivery,
    MailOutboxDispatchConfig, MailOutboxEntry, MailOutboxField, MailOutboxFieldProblem,
    MailOutboxRetryPolicy, MailOutboxStatus, MailOutboxStore, MailOutboxStoreError,
    MailRuntimeSettings, MailSendResult, MailSendTimeout, MailSender, MailTemplateCode,
    MemoryMailSender, RenderedMail, StoredMailPayload, legacy, memory_sender, memory_sender_ref,
    migrations,
};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::time::{Clock, ManualClock, SystemClock, TimestampProblem};
use chrono::{DateTime, Duration, Utc};
use common::{Backend, NoProduct, TestDatabase, at, lock, migrate_mail};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;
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

fn request(to_address: &str, now: DateTime<Utc>) -> MailOutboxCreate {
    MailOutboxCreate {
        idempotency_key: fresh_key(),
        template_code: MailTemplateCode::new("login_email_code"),
        to_address: to_address.to_owned(),
        to_name: Some("Operator".to_owned()),
        payload_json: StoredMailPayload::from(r#"{"code":"123456"}"#.to_owned()),
        next_attempt_at: now,
        now,
    }
}

/// Enqueues `request` on `db` in a transaction of its own (`create_in` takes only a
/// transaction).
async fn enqueue(
    store: &MailOutboxStore,
    db: &DatabaseConnection,
    request: MailOutboxCreate,
) -> Result<MailOutboxCreateOutcome, MailOutboxStoreError> {
    transaction::with_transaction(db, async |txn| store.create_in(txn, request).await).await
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

/// An empty database plus the mail set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
async fn the_mail_set_makes_the_store_ready(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = migrate_mail(&database.db).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE]
    );
    let store = MailOutboxStore::connect_with(&ready, instance()).expect("store");
    enqueue(
        &store,
        &database.db,
        request("operator@example.com", SystemClock.now()),
    )
    .await
    .expect("write")
    .created();
    assert_eq!(store.count_active().await.expect("count"), 1);
    let preflight = SchemaPreflight::new(&database.db)
        .require::<MailOutboxStore>()
        .run()
        .await
        .expect("preflight");
    MailOutboxStore::connect_with(&preflight, instance()).expect("store from the preflight");
    database.cleanup().await;
}

/// Without the mail set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
async fn without_the_mail_set_the_table_is_missing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = MailOutboxStore::connect_with(&ready, instance()).expect_err("mail not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("MailOutboxStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.mail`'s migrations"),
        "{error}"
    );

    let error = SchemaPreflight::new(&database.db)
        .require::<MailOutboxStore>()
        .run()
        .await
        .expect_err("no table");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_mail(&database.db).await.expect("migrate");
    database
        .db
        .execute_sql(&format!("ALTER TABLE {TABLE} DROP COLUMN last_error"))
        .await
        .expect("drop column");
    let error = migrate_mail(&database.db).await.expect_err("column gone");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["last_error"],
        }]
    );
    database.cleanup().await;
}

/// Extending the mail domain twice is an assembly error before any database access.
async fn extending_mail_twice_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let error = run_product_migrations::<NoProduct>(
        &database.db,
        ForgeMigrations::new()
            .extend(migrations())
            .extend(migrations()),
        &lock(),
    )
    .await
    .expect_err("mail twice");
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(domain))
                if domain == &DOMAIN
        ),
        "{error:?}"
    );
    assert!(
        !has_table(&database.db, FORGE_MIGRATION_TABLE).await,
        "nothing touched the database"
    );
    assert!(!has_table(&database.db, TABLE).await);
    database.cleanup().await;
}

/// History entries this build does not know stop startup before any change: the mail entries
/// when the domain is no longer extended, and a mail entry from a newer build.
async fn unknown_mail_history_is_refused(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    migrate_mail(&database.db).await.expect("migrate");

    let error = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect_err("mail dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.mail/m20261204_000001_mail_outbox"]
    );

    let future = "com.astercosm.forge.mail/m20991231_000001_future";
    database
        .db
        .execute_raw(Statement::from_sql_and_values(
            database.backend(),
            match database.backend() {
                DatabaseBackend::Postgres => {
                    "INSERT INTO aster_forge_migrations (version, applied_at) VALUES ($1, 0)"
                }
                _ => "INSERT INTO aster_forge_migrations (version, applied_at) VALUES (?, 0)",
            },
            [future.into()],
        ))
        .await
        .expect("record a future entry");
    let error = migrate_mail(&database.db)
        .await
        .expect_err("entry from a newer build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [future]);
    database.cleanup().await;
}

// --- Facade -----------------------------------------------------------------------------------

/// Every field at its limit and microsecond timestamps read back unchanged.
async fn facade_round_trip(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let address = format!("{}@example.com", long("a", 255 - "@example.com".len()));
    // A product's own code at the column's width.
    let code = format!("share_notice_{}", long("x", 64 - "share_notice_".len()));
    let full = MailOutboxCreate {
        // A key at its limit.
        idempotency_key: IdempotencyKey::parse(&long("k", IdempotencyKey::MAX_BYTES))
            .expect("a 191-byte key"),
        template_code: MailTemplateCode::parse(&code).expect("64-byte code"),
        to_address: address.clone(),
        to_name: Some(long("Name ", 255)),
        payload_json: StoredMailPayload::from(format!("{{\"text\":\"{}\"}}", long("p", 60_000))),
        next_attempt_at: at(90, 1),
        now: at(0, 2),
    };
    let entry = enqueue(&store, &database.db, full.clone())
        .await
        .expect("create")
        .created();
    assert_eq!(entry.template_code, full.template_code);
    assert_eq!(entry.template_code.as_str().len(), 64);
    assert_eq!(entry.to_address, address);
    assert_eq!(entry.to_address.len(), 255);
    assert_eq!(entry.to_name, full.to_name);
    assert_eq!(entry.payload_json, full.payload_json);
    assert_eq!(entry.status, MailOutboxStatus::Pending);
    assert_eq!(entry.attempt_count, 0);
    assert_eq!(entry.next_attempt_at, at(90, 1));
    assert_eq!(entry.processing_started_at, None);
    assert_eq!(entry.sent_at, None);
    assert_eq!(entry.last_error, None);
    assert_eq!(entry.created_at, at(0, 2));
    assert_eq!(entry.updated_at, at(0, 2));
    // Not due yet: nothing is active-and-due, but the row counts as active.
    assert_eq!(store.count_active().await.expect("count"), 1);
    database.cleanup().await;
}

/// Invalid requests are refused before anything is written, exactly one byte past each limit.
async fn invalid_requests_write_nothing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let now = SystemClock.now();
    for (invalid, field, problem) in [
        (
            MailOutboxCreate {
                to_address: " ".to_owned(),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::Empty,
        ),
        (
            MailOutboxCreate {
                to_address: long("a", 256),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                to_name: Some(long("n", 256)),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientName,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
    ] {
        let error = enqueue(&store, &database.db, invalid)
            .await
            .expect_err("invalid");
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem
            ),
            "{error:?}"
        );
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 0);
    database.cleanup().await;
}

/// The product error of a `with_transaction` callback in these tests.
#[derive(Debug)]
enum ProductError {
    Store(MailOutboxStoreError),
    Db(aster_forge_db::DbError),
    /// The product's own write failed, so its transaction rolls back.
    Refused,
}

impl From<aster_forge_db::DbError> for ProductError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Db(error)
    }
}

impl From<MailOutboxStoreError> for ProductError {
    fn from(error: MailOutboxStoreError) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for ProductError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Db(error) => error.fmt(formatter),
            Self::Refused => formatter.write_str("the product refused"),
        }
    }
}

/// `create_in` inside a `with_transaction` callback commits and rolls back with the product's
/// transaction, taken as the transaction itself or lent through a `TransactionRef` (as
/// `aster_forge_auth`'s witness lends it); a retry of a committed request inside another
/// transaction, lent or not, finds the row.
async fn create_in_follows_the_product_transaction(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let rolled_back = request("rolled-back@example.com", at(1, 0));
    let lent_rolled_back = request("lent-rolled-back@example.com", at(1, 0));
    let result = transaction::with_transaction(&database.db, async |txn| {
        store.create_in(txn, rolled_back.clone()).await?.created();
        store
            .create_in(
                &transaction::TransactionRef::new(txn),
                lent_rolled_back.clone(),
            )
            .await?
            .created();
        Err::<(), _>(ProductError::Refused)
    })
    .await;
    assert!(matches!(result, Err(ProductError::Refused)), "{result:?}");
    assert_eq!(count_rows(&database.db, TABLE).await, 0);

    // The keys of the rolled-back rows are free again.
    let (entry, lent) = transaction::with_transaction(&database.db, async |txn| {
        let entry = store.create_in(txn, rolled_back.clone()).await?.created();
        let lent = store
            .create_in(
                &transaction::TransactionRef::new(txn),
                lent_rolled_back.clone(),
            )
            .await?
            .created();
        Ok::<_, ProductError>((entry, lent))
    })
    .await
    .expect("commit");
    assert_eq!(count_rows(&database.db, TABLE).await, 2);
    assert_eq!(entry.to_address, "rolled-back@example.com");
    assert_eq!(lent.to_address, "lent-rolled-back@example.com");
    assert_eq!(fresh_entry(&database.db, entry.id).await, entry);
    assert_eq!(fresh_entry(&database.db, lent.id).await, lent);

    let again = transaction::with_transaction(&database.db, async |txn| {
        Ok::<_, ProductError>((
            store.create_in(txn, rolled_back.clone()).await?,
            store
                .create_in(
                    &transaction::TransactionRef::new(txn),
                    lent_rolled_back.clone(),
                )
                .await?,
        ))
    })
    .await
    .expect("retry");
    assert_eq!(
        again,
        (
            MailOutboxCreateOutcome::AlreadyPresent(entry),
            MailOutboxCreateOutcome::AlreadyPresent(lent)
        )
    );
    assert_eq!(count_rows(&database.db, TABLE).await, 2);
    database.cleanup().await;
}

// --- Idempotent creates (#232) ------------------------------------------------------------------

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::parse(value).expect("a valid key")
}

/// A retry with the same key and request returns the stored row and writes nothing, whatever
/// happened to the row since: still pending, claimed, or sent with its payload cleared.
async fn the_same_request_twice_is_one_row(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let first = MailOutboxCreate {
        idempotency_key: key("password_reset:42"),
        next_attempt_at: at(10, 5) + Duration::nanoseconds(300),
        ..request("retry@example.com", at(0, 0))
    };
    let created = enqueue(&store, &database.db, first.clone())
        .await
        .expect("create")
        .created();
    assert_eq!(created.idempotency_key, key("password_reset:42"));
    let retry = MailOutboxCreate {
        now: at(5, 0),
        next_attempt_at: at(10, 5) + Duration::nanoseconds(999),
        ..first.clone()
    };
    assert_eq!(
        enqueue(&store, &database.db, retry.clone())
            .await
            .expect("retry"),
        MailOutboxCreateOutcome::AlreadyPresent(created.clone())
    );
    assert_eq!(count_rows(&database.db, TABLE).await, 1);

    // Deliver it: the row is sent and its payload cleared; the retry still matches.
    let stats = at_time(&store, &clock, at(20, 0))
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.sent, 1);
    let MailOutboxCreateOutcome::AlreadyPresent(sent) = enqueue(&store, &database.db, retry)
        .await
        .expect("retry after the send")
    else {
        panic!("a retry after the send queued the mail again");
    };
    assert_eq!(sent.id, created.id);
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(sent.payload_json, StoredMailPayload::cleared());
    assert_eq!(sent, fresh_entry(&database.db, created.id).await);
    assert_eq!(count_rows(&database.db, TABLE).await, 1);
    database.cleanup().await;
}

/// A different content under a taken key is refused, field by field, and the stored row is
/// unchanged.
async fn a_different_request_under_a_taken_key_conflicts(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let first = MailOutboxCreate {
        idempotency_key: key("verify:7"),
        ..request("first@example.com", at(0, 0))
    };
    let created = enqueue(&store, &database.db, first.clone())
        .await
        .expect("create")
        .created();
    for different in [
        MailOutboxCreate {
            template_code: MailTemplateCode::new("password_reset"),
            ..first.clone()
        },
        MailOutboxCreate {
            to_address: "other@example.com".to_owned(),
            ..first.clone()
        },
        MailOutboxCreate {
            to_name: None,
            ..first.clone()
        },
        MailOutboxCreate {
            payload_json: StoredMailPayload::from(r#"{"code":"654321"}"#.to_owned()),
            ..first.clone()
        },
    ] {
        let error = enqueue(&store, &database.db, different)
            .await
            .expect_err("a conflict");
        assert!(
            matches!(error, MailOutboxStoreError::IdempotencyConflict),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the mail outbox idempotency key is already used by a different request"
        );
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 1);
    assert_eq!(fresh_entry(&database.db, created.id).await, created);
    database.cleanup().await;
}

/// A retry rebuilt later, with a fresh `next_attempt_at` and `now` (earlier or later, by a
/// microsecond or by minutes), is the same mail: `AlreadyPresent` with the stored row, which keeps
/// the first create's schedule. Only the content is compared, never a time.
async fn a_request_rebuilt_at_another_time_is_already_present(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let first = MailOutboxCreate {
        idempotency_key: key("verify:rebuilt"),
        next_attempt_at: at(10, 0),
        ..request("rebuilt@example.com", at(0, 0))
    };
    let created = enqueue(&store, &database.db, first.clone())
        .await
        .expect("create")
        .created();
    for (next_attempt_at, now) in [
        (at(10, 0) + Duration::microseconds(1), at(0, 0)),
        (at(10, 0) - Duration::microseconds(1), at(0, 0)),
        (at(40, 0), at(40, 0)),
        (at(5, 0), at(30, 0)),
    ] {
        let rebuilt = MailOutboxCreate {
            next_attempt_at,
            now,
            ..first.clone()
        };
        assert_eq!(
            enqueue(&store, &database.db, rebuilt)
                .await
                .expect("rebuilt retry"),
            MailOutboxCreateOutcome::AlreadyPresent(created.clone()),
            "a retry at {next_attempt_at} is the same mail"
        );
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 1);
    let stored = fresh_entry(&database.db, created.id).await;
    assert_eq!(stored, created);
    assert_eq!(stored.next_attempt_at, at(10, 0));
    database.cleanup().await;
}

/// Keys compare byte for byte on every backend: `Key` and `key` are two rows, even under
/// `MySQL`, whose default collation would fold them together.
async fn keys_differing_in_case_are_distinct(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    for value in ["Key", "key", "KEY"] {
        enqueue(
            &store,
            &database.db,
            MailOutboxCreate {
                idempotency_key: key(value),
                ..request("case@example.com", at(0, 0))
            },
        )
        .await
        .expect("create")
        .created();
    }
    assert_eq!(count_rows(&database.db, TABLE).await, 3);
    database.cleanup().await;
}

/// The response to a create is lost after its insert ran: the create is cancelled at the pause
/// point right after the insert, so the caller never learns the outcome, and the product's
/// transaction commits all the same (as when only the response to its COMMIT is lost). Retrying
/// the same request returns the row the lost attempt stored, and there is exactly one.
async fn a_retry_after_a_lost_response_finds_the_row(backend: Backend) {
    use aster_forge_db::interleave::{InterleaveError, Scenario};

    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: key("login_code:session-9"),
        ..request("lost@example.com", at(3, 4))
    };
    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("mail_outbox_create.after_insert")
        .expect("arm");
    let txn = std::sync::Arc::new(transaction::begin(&database.db).await.expect("begin"));
    let (writer, writer_txn, lost) = (store.clone(), txn.clone(), mail.clone());
    let create = scenario.spawn("create", async move {
        writer.create_in(writer_txn.as_ref(), lost).await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    create.abort();
    drop(paused);
    assert!(matches!(
        create.join().await,
        Err(InterleaveError::TaskCancelled { .. })
    ));
    after_insert.disarm();
    let txn =
        std::sync::Arc::into_inner(txn).expect("the cancelled create released the transaction");
    transaction::commit(txn).await.expect("commit");

    let MailOutboxCreateOutcome::AlreadyPresent(entry) = enqueue(&store, &database.db, mail)
        .await
        .expect("the retry")
    else {
        panic!("the retry queued the mail a second time");
    };
    assert_eq!(count_rows(&database.db, TABLE).await, 1, "exactly one row");
    assert_eq!(entry, fresh_entry(&database.db, entry.id).await);
    assert_eq!(entry.to_address, "lost@example.com");
    database.cleanup().await;
}

/// A retry inside a transaction whose snapshot predates the row: `MySQL`'s repeatable read would
/// hide the row from a plain read, although the insert already found its key taken. The read
/// after a conflict is a locking read, which sees the latest committed row. (`SQLite` has one
/// writer: the other connection could not commit while this transaction reads.)
#[cfg(feature = "database-container-tests")]
async fn a_retry_in_an_older_snapshot_finds_the_row(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: key("snapshot:1"),
        ..request("snapshot@example.com", at(0, 0))
    };
    let other = database.second_connection().await;
    let txn = transaction::begin(&database.db).await.expect("begin");
    // The first read starts the transaction's snapshot, before the row exists.
    assert_eq!(count_rows(&txn, TABLE).await, 0);
    let created = enqueue(&store, &other, mail.clone())
        .await
        .expect("create elsewhere")
        .created();
    let outcome = store.create_in(&txn, mail).await.expect("the retry");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(outcome, MailOutboxCreateOutcome::AlreadyPresent(created));
    other.close().await.expect("close");
    database.cleanup().await;
}

/// Concurrent creates of one request, each in a transaction on its own connection: exactly one
/// queues the row, every other one returns it. On `PostgreSQL` and `MySQL` the inserts race on
/// the unique key: a loser waits for the winner's transaction, then reads its row. On `SQLite`
/// the transactions begin `IMMEDIATE`, so the writers queue at BEGIN and each later one finds the
/// committed row: the ordering is structural there, the outcome the same.
async fn concurrent_creates_of_one_request_queue_one_row(backend: Backend) {
    const WRITERS: usize = 8;
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: key("invite:team-3:user-8"),
        ..request("race@example.com", at(0, 0))
    };
    let mut connections = Vec::new();
    for _ in 0..WRITERS {
        connections.push(database.second_connection().await);
    }
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut writers = Vec::new();
    for connection in &connections {
        let (store, connection, mail, start) = (
            store.clone(),
            connection.clone(),
            mail.clone(),
            start.clone(),
        );
        writers.push(tokio::spawn(async move {
            start.wait().await;
            enqueue(&store, &connection, mail).await
        }));
    }
    let mut created = Vec::new();
    let mut present = Vec::new();
    for writer in writers {
        match writer.await.expect("writer task").expect("create") {
            MailOutboxCreateOutcome::Created(entry) => created.push(entry),
            MailOutboxCreateOutcome::AlreadyPresent(entry) => present.push(entry),
        }
    }
    assert_eq!(created.len(), 1, "exactly one writer queued the row");
    assert_eq!(present.len(), WRITERS - 1);
    assert!(present.iter().all(|entry| *entry == created[0]));
    assert_eq!(count_rows(&database.db, TABLE).await, 1);
    for connection in connections {
        connection.close().await.expect("close");
    }
    database.cleanup().await;
}

/// One dispatch pass: the delivered row is marked sent with its payload cleared, the failing one
/// goes to retry with the delivery error; neither stays due.
async fn dispatch_marks_sent_and_retry(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let due = SystemClock.now() - Duration::seconds(5);
    let sent = enqueue(&store, &database.db, request("ok@example.com", due))
        .await
        .expect("row")
        .created();
    enqueue(&store, &database.db, request("down@example.com", due))
        .await
        .expect("row")
        .created();
    let config = threshold_config();
    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| async move {
                if delivery.row().to_address == "ok@example.com" {
                    assert_eq!(delivery.row().payload_json.as_ref(), r#"{"code":"123456"}"#);
                    send(delivery).await
                } else {
                    Err(TestDispatchError::Delivery)
                }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.claimed, 2);
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.retried, 1);
    assert_eq!(store.count_active().await.expect("count"), 1, "the retry");
    let payload: String = database
        .db
        .query_one_raw(Statement::from_string(
            database.backend(),
            format!("SELECT payload_json FROM {TABLE} WHERE id = {}", sent.id),
        ))
        .await
        .expect("payload")
        .expect("row")
        .try_get_by_index(0)
        .expect("text");
    assert_eq!(payload, StoredMailPayload::CLEARED_JSON);
    database.cleanup().await;
}

/// Every message of an outbox row carries the row's idempotency key, and so one stable
/// `Message-ID` (#239). The first send is accepted by the server but fails locally (the reply was
/// lost, RFC 5321 §4.5.3.2.6), so the row is retried and delivered again: both messages carry
/// the row's key and the same id.
async fn every_delivery_of_a_row_carries_its_message_id(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let due = instant();
    let row = enqueue(&store, &database.db, request("message-id@example.com", due))
        .await
        .expect("row")
        .created();
    let sender = test_sender(std::time::Duration::from_secs(15), 1);
    let stats = at_time(&store, &clock, due)
        .dispatch_due(
            &threshold_config(),
            &sender,
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("first dispatch");
    assert_eq!((stats.claimed, stats.retried), (1, 1));
    let retry_at = due + Duration::seconds(threshold_config().retry_policy.retry_delay_secs(1));
    let stats = at_time(&store, &clock, retry_at)
        .dispatch_due(
            &threshold_config(),
            &sender,
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("redelivery");
    assert_eq!((stats.claimed, stats.sent), (1, 1));

    let messages = captured(&sender);
    assert_eq!(messages.len(), 2, "the delivery and the redelivery");
    for message in &messages {
        assert_eq!(
            message.idempotency_key.as_ref(),
            Some(&row.idempotency_key),
            "the message carries the row's key"
        );
        assert_eq!(message.to.address, row.to_address);
        assert_eq!(message.from.address, mail_settings().from_address);
    }
    let message_id = messages[0]
        .message_id()
        .expect("an outbox message has a Message-ID");
    assert_eq!(
        messages[1].message_id(),
        Some(message_id),
        "a redelivery carries the same Message-ID"
    );
    database.cleanup().await;
}

/// Only the row's own successful send marks it sent: a `deliver` that returns `Ok(())` without
/// sending (one that kept an earlier row's outcome, for example) leaves the row for a retry with
/// the unsent error and its payload.
async fn a_delivery_that_did_not_send_is_not_marked_sent(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let due = instant();
    let row = enqueue(&store, &database.db, request("unsent@example.com", due))
        .await
        .expect("row")
        .created();
    let sender = memory_sender();
    let stats = at_time(&store, &clock, due)
        .dispatch_due(
            &threshold_config(),
            &sender,
            |_delivery| async { Ok::<(), TestDispatchError>(()) },
            |_context, _attempt, _subject| async { panic!("nothing was sent") },
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent, stats.retried), (1, 0, 1));
    let stored = fresh_entry(&database.db, row.id).await;
    assert_eq!(stored.status, MailOutboxStatus::Retry);
    assert_eq!(
        stored.last_error.as_deref(),
        Some("mail outbox delivery returned without sending the mail")
    );
    assert_eq!(stored.payload_json, row.payload_json, "the payload is kept");
    assert!(captured(&sender).is_empty(), "no mail went out");
    database.cleanup().await;
}

/// A product code outside the codes Forge used to enumerate goes through enqueue, claim and
/// delivery unchanged, and is stored as written.
async fn a_product_template_code_round_trips(backend: Backend) {
    const QUOTA_WARNING: MailTemplateCode = MailTemplateCode::new("quota_warning_90");
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let row = enqueue(
        &store,
        &database.db,
        MailOutboxCreate {
            template_code: QUOTA_WARNING,
            ..request(
                "quota@example.com",
                SystemClock.now() - Duration::seconds(1),
            )
        },
    )
    .await
    .expect("row")
    .created();
    assert_eq!(
        stored_template_code(&database, row.id).await,
        "quota_warning_90"
    );
    let delivered = std::sync::Mutex::new(Vec::new());
    let sent = std::sync::Mutex::new(Vec::new());
    let stats = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery| async {
                delivered
                    .lock()
                    .expect("delivered")
                    .push(delivery.row().template_code.clone());
                send(delivery).await
            },
            |context, _attempt, _subject| async {
                sent.lock().expect("sent").push(context.template_code);
            },
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent), (1, 1));
    assert_eq!(*delivered.lock().expect("delivered"), [QUOTA_WARNING]);
    assert_eq!(*sent.lock().expect("sent"), ["quota_warning_90"]);
    database.cleanup().await;
}

/// A row whose stored code breaks the rules (written outside the store) fails the listing with
/// a database error instead of reaching delivery as an unchecked code.
async fn a_stored_code_breaking_the_rules_fails_the_listing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let row = enqueue(
        &store,
        &database.db,
        request(
            "tampered@example.com",
            SystemClock.now() - Duration::seconds(1),
        ),
    )
    .await
    .expect("row")
    .created();
    database
        .db
        .execute_sql(&format!(
            "UPDATE {TABLE} SET template_code = 'Login-Code' WHERE id = {}",
            row.id
        ))
        .await
        .expect("tamper");
    let error = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect_err("an invalid stored code");
    assert!(
        matches!(
            error,
            TestDispatchError::Store(MailOutboxStoreError::Database(_))
        ),
        "{error:?}"
    );
    database.cleanup().await;
}

async fn stored_template_code(database: &TestDatabase, id: i64) -> String {
    database
        .db
        .query_one_raw(Statement::from_string(
            database.backend(),
            format!("SELECT template_code FROM {TABLE} WHERE id = {id}"),
        ))
        .await
        .expect("code query")
        .expect("row")
        .try_get_by_index(0)
        .expect("text")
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
    MailOutboxDispatchConfig::new(20, 1, MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN))
}

/// The takeover window of a pass through the tests' sender ([`memory_sender`]).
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
        encryption_enabled: DEFAULT_MAIL_SECURITY,
    }
}

/// What `deliver` receives from `dispatch_due`.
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

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn test_sender(timeout: std::time::Duration, fail_after_accepting: usize) -> Arc<dyn MailSender> {
    Arc::new(TestSender {
        timeout: MailSendTimeout::new(timeout).expect("a valid send timeout"),
        inner: MemoryMailSender::default(),
        fail_after_accepting: std::sync::Mutex::new(fail_after_accepting),
    })
}

/// Every message a [`TestSender`] (or a memory sender) captured, failed sends included.
fn captured(sender: &Arc<dyn MailSender>) -> Vec<MailMessage> {
    match sender.as_any().downcast_ref::<TestSender>() {
        Some(test) => test.inner.messages(),
        None => memory_sender_ref(sender)
            .map(MemoryMailSender::messages)
            .expect("a memory or test sender"),
    }
}

/// The mail set migrated, its stores reading `clock` (#286).
async fn ready_at(db: &DatabaseConnection, clock: &ManualClock) -> ForgeReady {
    migrate_mail(db)
        .await
        .expect("migrate")
        .with_clock(Arc::new(clock.clone()))
}

/// Another dispatcher on the same database, with its own clock reading `at`.
async fn dispatcher(db: &DatabaseConnection, at: DateTime<Utc>) -> (MailOutboxStore, ManualClock) {
    let clock = ManualClock::new(at);
    let store =
        MailOutboxStore::connect_with(&ready_at(db, &clock).await, instance()).expect("store");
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

/// A row is due exactly at `next_attempt_at` on the injected clock, not a tick before; a failed
/// delivery schedules the retry from the same clock, due exactly `retry_delay_secs(1)` later.
async fn a_row_is_due_exactly_at_its_next_attempt(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let due = instant();
    enqueue(
        &store,
        &database.db,
        MailOutboxCreate {
            now: due - Duration::seconds(1),
            ..request("due@example.com", due)
        },
    )
    .await
    .expect("row")
    .created();
    assert_eq!(
        claimed_at(&store, &clock, due - TICK).await,
        0,
        "a tick early"
    );
    // Exactly due: claimed, and the failed delivery is scheduled from this same instant.
    let failed_at = due;
    let stats = at_time(&store, &clock, failed_at)
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |_delivery| async { Err::<(), _>(TestDispatchError::Delivery) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.retried), (1, 1), "exactly due");
    let retry_due = failed_at
        + Duration::seconds(
            MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).retry_delay_secs(1),
        );
    assert_eq!(
        claimed_at(&store, &clock, retry_due - TICK).await,
        0,
        "a tick before the retry"
    );
    assert_eq!(
        claimed_at(&store, &clock, retry_due).await,
        1,
        "exactly at the retry"
    );
    assert_eq!(store.count_active().await.expect("count"), 0, "sent");
    database.cleanup().await;
}

/// A processing row can be taken over exactly the takeover window (`processing_stale`) after its claim on the
/// injected clock, not a tick before.
async fn a_processing_row_is_taken_over_exactly_when_stale(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let claimed = instant();
    let (store, _clock) = dispatcher(&database.db, claimed).await;
    enqueue(
        &store,
        &database.db,
        request("stuck@example.com", claimed - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    let stale = claimed + takeover_window();
    let seen = std::sync::Mutex::new(Vec::new());
    let (taker, taker_clock) = dispatcher(&database.db, stale).await;
    let (taker, taker_clock, seen_ref) = (&taker, &taker_clock, &seen);
    let stats = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            // While this claim is still processing, a second dispatcher looks at the row.
            |delivery| async move {
                let early = claimed_at(taker, taker_clock, stale - TICK).await;
                let takeover = claimed_at(taker, taker_clock, stale).await;
                seen_ref.lock().expect("seen").extend([early, takeover]);
                send(delivery).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.claimed, 1, "the first claim");
    assert_eq!(
        seen.into_inner().expect("seen"),
        [0, 1],
        "no takeover a tick before stale, a takeover exactly at it"
    );
    database.cleanup().await;
}

/// The claimant's own window decides when its claim may be taken over (#239). A dispatcher with
/// a one-hour send timeout claims a row; while it is still sending, a dispatcher with a
/// one-second timeout looks at the row: not at the end of its own, shorter window (where the
/// taker's window used to decide), not a tick before the claimant's deadline, and exactly at it.
async fn a_takeover_waits_for_the_claimants_own_deadline(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let claimed = instant();
    let (long_store, _long_clock) = dispatcher(&database.db, claimed).await;
    let (short_store, short_clock) = dispatcher(&database.db, claimed).await;
    let (long, short) = (
        test_sender(std::time::Duration::from_hours(1), 0),
        test_sender(std::time::Duration::from_secs(1), 0),
    );
    let window = |sender: &Arc<dyn MailSender>| {
        Duration::from_std(threshold_config().processing_stale(sender.send_timeout()))
            .expect("a window")
    };
    let (long_window, short_window) = (window(&long), window(&short));
    assert!(short_window < long_window);
    let row = enqueue(
        &long_store,
        &database.db,
        request("long@example.com", claimed - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    let seen = std::sync::Mutex::new(Vec::new());
    let (db, short_store, short_clock, short, seen_ref) =
        (&database.db, &short_store, &short_clock, &short, &seen);
    let stats = long_store
        .dispatch_due(
            &threshold_config(),
            &long,
            |delivery| async move {
                assert_eq!(
                    fresh_entry(db, delivery.row().id).await.claim_stale_at,
                    Some(claimed + long_window),
                    "the claim records the claimant's own deadline"
                );
                let mut takeovers = Vec::new();
                for at in [
                    claimed + short_window,
                    claimed + long_window - TICK,
                    claimed + long_window,
                ] {
                    takeovers.push(claimed_through(short_store, short_clock, short, at).await);
                }
                seen_ref.lock().expect("seen").extend(takeovers);
                send(delivery).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("long dispatch");
    assert_eq!(
        seen.into_inner().expect("seen"),
        [0, 0, 1],
        "no takeover at the taker's window or a tick before the claimant's deadline, one at it"
    );
    assert_eq!((stats.claimed, stats.claims_lost), (1, 1), "taken over");
    let taken = fresh_entry(&database.db, row.id).await;
    assert_eq!(taken.status, MailOutboxStatus::Sent, "the takeover's send");
    database.cleanup().await;
}

// --- Claim time --------------------------------------------------------------------------------

/// What a paused pass's `deliver` saw: the claim time and deadline stored for its row when it
/// started, or `None` when `deliver` never ran.
type Delivered = Arc<std::sync::Mutex<Option<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)>>>;

/// Spawns one pass of `store` at `clock` through `sender` in `scenario`. Its `deliver` records
/// in `delivered` what is stored for the claimed row, then sends.
fn spawn_pass(
    scenario: &aster_forge_db::interleave::Scenario,
    store: &MailOutboxStore,
    db: &DatabaseConnection,
    sender: &Arc<dyn MailSender>,
    delivered: &Delivered,
) -> aster_forge_db::interleave::ScenarioTask<Result<DispatchStats, TestDispatchError>> {
    let (store, db, sender, delivered) =
        (store.clone(), db.clone(), sender.clone(), delivered.clone());
    scenario.spawn("dispatch", async move {
        store
            .dispatch_due(
                &threshold_config(),
                &sender,
                |delivery| {
                    let (db, delivered) = (db.clone(), delivered.clone());
                    async move {
                        let claimed = fresh_entry(&db, delivery.row().id).await;
                        *delivered.lock().expect("delivered") =
                            Some((claimed.processing_started_at, claimed.claim_stale_at));
                        send(delivery).await
                    }
                },
                |_context, _attempt, _subject| async {},
                |_context, _attempt, _error| async {},
            )
            .await
    })
}

/// A claim delayed before it takes effect records its claim time and deadline from when it took
/// effect, never from before the delay (#239). Another connection holds the row's write lock
/// while the pass lists the row and starts its claim, so the claim waits for it; the pass then
/// pauses right after it got the lock (`mail_outbox_claim.locked`), standing for the rest of
/// any wait, while the clock moves on ten minutes. The claim records the later time and the
/// full window from it. (A claim that read the clock before the lock would record a deadline
/// ten minutes early, and another dispatcher could take the row over while this one still
/// sends.)
async fn a_delayed_claim_takes_its_deadline_from_after_the_lock(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let listed_at = instant();
    let row = enqueue(
        &store,
        &database.db,
        request("delayed@example.com", listed_at - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    clock.set(listed_at);
    let other = database.second_connection().await;
    // `BEGIN IMMEDIATE` holds the writer lock on SQLite; the row lock elsewhere.
    let holder = transaction::begin(&other).await.expect("begin");
    if !matches!(backend, Backend::Sqlite) {
        holder
            .execute_sql(&format!(
                "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
                row.id
            ))
            .await
            .expect("lock the row");
    }

    let scenario = aster_forge_db::interleave::Scenario::new();
    let locked = scenario.arm("mail_outbox_claim.locked").expect("arm");
    let delivered = Delivered::default();
    let pass = spawn_pass(
        &scenario,
        &store,
        &database.db,
        &memory_sender(),
        &delivered,
    );
    transaction::rollback(holder)
        .await
        .expect("release the lock");
    let paused = locked.reached().await.expect("the claim got the lock");
    let effective = listed_at + Duration::minutes(10);
    clock.set(effective);
    paused.release();
    let stats = pass.join().await.expect("pass task").expect("dispatch");
    locked.disarm();
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    assert_eq!(
        delivered.lock().expect("delivered").take(),
        Some((Some(effective), Some(effective + takeover_window()))),
        "the claim time and deadline are from after the lock"
    );
    other.close().await.expect("close");
    database.cleanup().await;
}

/// The window left after a claim must cover the whole send timeout before `deliver` starts
/// (#239). The pass pauses right after its claim committed (`mail_outbox_claim.committed`) and
/// the clock moves on: to one tick short of the send timeout before the deadline, the claim is
/// released unsent (due again at once, attempt count unchanged, the reason as its error); to
/// exactly the send timeout before it, the next pass delivers.
async fn a_claim_without_a_send_timeout_left_is_released_unsent(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let first = instant();
    let row = enqueue(
        &store,
        &database.db,
        request("late@example.com", first - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    let sender = memory_sender();
    let send_timeout = Duration::from_std(sender.send_timeout().get()).expect("a timeout");
    clock.set(first);
    let scenario = aster_forge_db::interleave::Scenario::new();
    let committed = scenario.arm("mail_outbox_claim.committed").expect("arm");

    // One tick short: released unsent.
    let delivered = Delivered::default();
    let pass = spawn_pass(&scenario, &store, &database.db, &sender, &delivered);
    let paused = committed.reached().await.expect("the claim committed");
    let released_at = first + takeover_window() - send_timeout + TICK;
    clock.set(released_at);
    paused.release();
    let stats = pass.join().await.expect("pass task").expect("dispatch");
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried),
        (1, 0, 1),
        "{stats:?}"
    );
    assert_eq!(
        *delivered.lock().expect("delivered"),
        None,
        "never delivered"
    );
    assert!(captured(&sender).is_empty(), "nothing sent");
    let released = fresh_entry(&database.db, row.id).await;
    assert_eq!(
        (
            released.status,
            released.attempt_count,
            released.next_attempt_at,
            released.claim_stale_at,
        ),
        (MailOutboxStatus::Retry, 0, released_at, None),
        "due again at once, the attempt not counted"
    );
    assert!(
        released
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("mail outbox claim released unsent")),
        "{:?}",
        released.last_error
    );

    // Exactly the send timeout left: delivered.
    let second = released_at;
    clock.set(second);
    let pass = spawn_pass(&scenario, &store, &database.db, &sender, &delivered);
    let paused = committed.reached().await.expect("the claim committed");
    clock.set(second + takeover_window() - send_timeout);
    paused.release();
    let stats = pass.join().await.expect("pass task").expect("dispatch");
    committed.disarm();
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    assert_eq!(
        *delivered.lock().expect("delivered"),
        Some((Some(second), Some(second + takeover_window()))),
        "delivered from the second claim"
    );
    assert_eq!(captured(&sender).len(), 1, "sent once");
    database.cleanup().await;
}

// --- Claim fencing ----------------------------------------------------------------------------

/// What the first claimant's delivery does once the takeover is delivering.
#[derive(Clone, Copy, Debug)]
enum FirstOutcome {
    Sent,
    Retry,
    Failed,
}

impl FirstOutcome {
    /// The first claimant's configuration: `Failed` needs its delivery to be the last attempt.
    fn config(self) -> MailOutboxDispatchConfig {
        let max_attempts = match self {
            Self::Sent | Self::Retry => 3,
            Self::Failed => 1,
        };
        MailOutboxDispatchConfig::new(
            20,
            1,
            MailOutboxRetryPolicy::new(max_attempts, DEFAULT_ERROR_MAX_LEN),
        )
    }

    async fn deliver(self, delivery: Delivery) -> Result<(), TestDispatchError> {
        match self {
            Self::Sent => send(delivery).await,
            Self::Retry | Self::Failed => Err(TestDispatchError::Delivery),
        }
    }
}

/// `claimed_by` records the instance that claimed the row last, for operators: unset on create,
/// the claimant while it delivers, overwritten by a takeover from another instance, and kept by
/// the sent mark. The first instance's mark is still refused by the version fence alone
/// (`a_taken_over_claim_cannot_overwrite_the_takeover` runs the same takeover within one
/// instance, where `claimed_by` cannot tell the claims apart).
async fn a_takeover_records_the_new_claimant(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let claimed = instant();
    let takeover_at = claimed + takeover_window();
    let (first_id, second_id) = (&instance(), &instance());
    let first_store = MailOutboxStore::connect_with(
        &ready_at(&database.db, &ManualClock::new(claimed)).await,
        first_id.clone(),
    )
    .expect("store");
    let second_store = MailOutboxStore::connect_with(
        &ready_at(&database.db, &ManualClock::new(takeover_at)).await,
        second_id.clone(),
    )
    .expect("store");
    let db = &database.db;
    let row = enqueue(
        &first_store,
        &database.db,
        request("claimant@example.com", claimed - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    assert_eq!(row.claimed_by, None, "no claim yet");
    let (first_delivering, takeover_delivering, release_takeover) =
        (&Notify::new(), &Notify::new(), &Notify::new());
    let first = async {
        first_store
            .dispatch_due(
                &threshold_config(),
                &memory_sender(),
                |delivery| async move {
                    let delivered = delivery.row();
                    assert_eq!(delivered.claimed_by.as_ref(), Some(first_id));
                    assert_eq!(
                        fresh_entry(db, delivered.id).await.claimed_by,
                        Some(first_id.clone())
                    );
                    first_delivering.notify_one();
                    takeover_delivering.notified().await;
                    send(delivery).await
                },
                |_context, _attempt, _subject| async { panic!("the first claim was lost") },
                |_context, _attempt, _error| async { panic!("the first claim was lost") },
            )
            .await
            .expect("first dispatch")
    };
    let takeover = async {
        first_delivering.notified().await;
        let stats = second_store
            .dispatch_due(
                &threshold_config(),
                &memory_sender(),
                |delivery| async move {
                    let taken = delivery.row();
                    assert_eq!(taken.claimed_by.as_ref(), Some(second_id));
                    assert_eq!(
                        fresh_entry(db, taken.id).await.claimed_by,
                        Some(second_id.clone()),
                        "the takeover overwrote the claimant"
                    );
                    takeover_delivering.notify_one();
                    release_takeover.notified().await;
                    send(delivery).await
                },
                |_context, _attempt, _subject| async {},
                |_context, _attempt, _error| async {},
            )
            .await
            .expect("takeover dispatch");
        assert_eq!(stats.claimed, 1, "the stale claim was not taken over");
        stats
    };
    // The first claimant finishes (and loses its mark) before the takeover is released.
    let (first_stats, takeover_stats) = tokio::join!(
        async {
            let stats = first.await;
            release_takeover.notify_one();
            stats
        },
        takeover
    );
    assert_eq!((first_stats.claimed, first_stats.claims_lost), (1, 1));
    assert_eq!((takeover_stats.claimed, takeover_stats.sent), (1, 1));
    let sent = fresh_entry(&database.db, row.id).await;
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(
        sent.claimed_by,
        Some(second_id.clone()),
        "the sent mark keeps the claimant"
    );
    database.cleanup().await;
}

/// A row claimed by a first dispatcher at `claimed` is taken over by a second one at the stale
/// threshold while the first is still delivering. The first then finishes with `outcome`: its
/// mark writes nothing and the pass reports the lost claim, the row stays the takeover's claim
/// with its payload, and the takeover's own mark applies.
async fn a_taken_over_claim_cannot_overwrite_the_takeover(backend: Backend, outcome: FirstOutcome) {
    let database = TestDatabase::new(backend).await;
    let claimed = instant();
    let takeover_at = claimed + takeover_window();
    let (store, _clock) = dispatcher(&database.db, claimed).await;
    let (taker, _taker_clock) = dispatcher(&database.db, takeover_at).await;
    let row = enqueue(
        &store,
        &database.db,
        request("contended@example.com", claimed - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    let (first_delivering, takeover_delivering, release_takeover) =
        (&Notify::new(), &Notify::new(), &Notify::new());

    let first = async {
        let stats = store
            .dispatch_due(
                &outcome.config(),
                &memory_sender(),
                |delivery| async move {
                    first_delivering.notify_one();
                    takeover_delivering.notified().await;
                    outcome.deliver(delivery).await
                },
                |_context, _attempt, _subject| async { panic!("the first claim was lost") },
                |_context, _attempt, _error| async { panic!("the first claim was lost") },
            )
            .await
            .expect("first dispatch");
        // The takeover is still delivering: the row must still be its claim.
        let row_now = stored_row(&database, row.id).await;
        release_takeover.notify_one();
        (stats, row_now)
    };
    let takeover = async {
        first_delivering.notified().await;
        let stats = taker
            .dispatch_due(
                &threshold_config(),
                &memory_sender(),
                |delivery| async move {
                    assert_eq!(delivery.row().processing_started_at, Some(takeover_at));
                    takeover_delivering.notify_one();
                    release_takeover.notified().await;
                    send(delivery).await
                },
                |_context, _attempt, _subject| async {},
                |_context, _attempt, _error| async {},
            )
            .await
            .expect("takeover dispatch");
        // Without a takeover the first claimant would wait for it forever: fail instead.
        assert_eq!(
            stats.claimed, 1,
            "{outcome:?}: the stale claim was not taken over"
        );
        stats
    };
    let ((first_stats, while_taken_over), takeover_stats) = tokio::join!(first, takeover);

    assert_eq!(
        first_stats,
        DispatchStats {
            claimed: 1,
            claims_lost: 1,
            ..DispatchStats::default()
        },
        "{outcome:?}"
    );
    assert_eq!(
        while_taken_over,
        StoredRow {
            status: "processing".to_owned(),
            attempt_count: 0,
            processing_started_at: Some(takeover_at),
            payload_json: r#"{"code":"123456"}"#.to_owned(),
        },
        "{outcome:?}: the first claimant's mark wrote nothing"
    );
    assert_eq!(
        (takeover_stats.claimed, takeover_stats.sent),
        (1, 1),
        "{outcome:?}: the takeover's outcome stands"
    );
    assert_eq!(
        stored_row(&database, row.id).await,
        StoredRow {
            status: "sent".to_owned(),
            attempt_count: 0,
            processing_started_at: None,
            payload_json: StoredMailPayload::CLEARED_JSON.to_owned(),
        },
        "{outcome:?}"
    );
    database.cleanup().await;
}

/// A row that a second dispatcher claims, fails and schedules for a retry after the first one
/// listed it, due again exactly when the first one reaches it, is not claimed from the first
/// one's stale listing. Every delivery sees the row as claimed, so this row is delivered exactly
/// `max_attempts` times.
async fn a_retry_after_the_listing_does_not_lose_an_attempt(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let first_at = instant();
    let (store, clock) = dispatcher(&database.db, first_at).await;
    let created = first_at - Duration::seconds(10);
    enqueue(&store, &database.db, request("first@example.com", created))
        .await
        .expect("row")
        .created();
    let contended = enqueue(
        &store,
        &database.db,
        MailOutboxCreate {
            now: created + TICK,
            ..request("contended@example.com", created)
        },
    )
    .await
    .expect("row")
    .created();
    let policy = MailOutboxRetryPolicy::new(2, DEFAULT_ERROR_MAX_LEN);
    let config = MailOutboxDispatchConfig::new(20, 1, policy.clone());
    // The second dispatcher's retry is due exactly at the first one's clock.
    let second_at = first_at - Duration::seconds(policy.retry_delay_secs(1));
    let deliveries = std::sync::Mutex::new(Vec::new());
    let (second_store, _second_clock) = dispatcher(&database.db, second_at).await;

    // Delivers at `now`: records the attempt count and claim, and fails the contended row.
    let (deliveries_ref, contended_id) = (&deliveries, contended.id);
    let deliver = move |delivery: Delivery, now: DateTime<Utc>| async move {
        let row = delivery.row();
        assert_eq!(row.status, MailOutboxStatus::Processing, "the claimed row");
        assert_eq!(row.processing_started_at, Some(now), "the claimed row");
        if row.id == contended_id {
            let mut seen = deliveries_ref.lock().expect("deliveries");
            seen.push(row.attempt_count);
            Err(TestDispatchError::Delivery)
        } else {
            send(delivery).await
        }
    };

    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| async {
                if delivery.row().id != contended.id {
                    // While the first dispatcher delivers the first row, a second one with an
                    // earlier clock claims the contended row and fails it.
                    let second = second_store
                        .dispatch_due(
                            &config,
                            &memory_sender(),
                            |delivery| deliver(delivery, second_at),
                            |_context, _attempt, _subject| async {},
                            |_context, _attempt, _error| async {},
                        )
                        .await
                        .expect("second dispatch");
                    assert_eq!((second.claimed, second.retried), (1, 1));
                }
                deliver(delivery, first_at).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("first dispatch");
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried),
        (1, 1, 0),
        "the stale listing does not claim the contended row: {stats:?}"
    );
    assert_eq!(*deliveries.lock().expect("deliveries"), [0]);

    // The contended row's retry is due at the first dispatcher's clock: its last attempt.
    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| deliver(delivery, first_at),
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("last attempt");
    assert_eq!((stats.claimed, stats.failed), (1, 1));
    assert_eq!(
        *deliveries.lock().expect("deliveries"),
        [0, 1],
        "exactly max_attempts deliveries, each with the stored attempt count"
    );
    let failed = stored_row(&database, contended.id).await;
    assert_eq!(
        (failed.status.as_str(), failed.attempt_count),
        ("failed", 2)
    );
    assert_eq!(
        claimed_at(&store, &clock, first_at + Duration::days(1)).await,
        0
    );
    database.cleanup().await;
}

// --- Returned rows ----------------------------------------------------------------------------

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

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

/// Every entry `create_in` returns equals a fresh read of its row, field by field, on
/// every backend: the timestamps are truncated to microseconds the same way everywhere,
/// including before 1970 and 2000 (where `PostgreSQL`'s wire format counts from) and at both
/// ends of `MySQL`'s `datetime(6)` range. The claimed row `deliver` receives, built from the
/// listing and a clock reading with sub-microsecond digits, equals a fresh read too.
async fn returned_rows_equal_a_fresh_read(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let sub_micro = Duration::nanoseconds(999);
    let cases = [
        (at(0, 1) + sub_micro, at(0, 1)),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
        (
            utc("1969-12-31T23:59:59.000000001Z"),
            utc("1969-12-31T23:59:59Z"),
        ),
        (
            utc("1000-01-01T00:00:00.000000999Z"),
            utc("1000-01-01T00:00:00Z"),
        ),
        (
            utc("9999-12-31T23:59:59.499999999Z"),
            utc("9999-12-31T23:59:59.499999Z"),
        ),
    ];
    let mut returned = Vec::new();
    for (written, stored) in cases {
        // `now` and `next_attempt_at` differ, so a swap between them shows.
        let entry = enqueue(
            &store,
            &database.db,
            MailOutboxCreate {
                next_attempt_at: written,
                ..request("returned@example.com", at(1, 2) + sub_micro)
            },
        )
        .await
        .expect("create")
        .created();
        assert_eq!(
            entry.next_attempt_at, stored,
            "{written} truncates to {stored}"
        );
        assert_eq!(entry.created_at, at(1, 2));
        returned.push(entry);
    }
    let txn = transaction::begin(&database.db).await.expect("begin");
    let in_txn = store
        .create_in(&txn, request("in-txn@example.com", at(5, 7) + sub_micro))
        .await
        .expect("create in the transaction")
        .created();
    transaction::commit(txn).await.expect("commit");
    assert_eq!(in_txn.next_attempt_at, at(5, 7));
    returned.push(in_txn);

    // A fresh read, on a connection the creates never used.
    let reader = database.second_connection().await;
    for entry in &returned {
        assert_eq!(
            &fresh_entry(&reader, entry.id).await,
            entry,
            "the returned entry is the stored row"
        );
    }

    // Every row except the one due in 9999 is due at this reading; its claim writes the reading.
    let reading = at(60, 3) + sub_micro;
    let compared = std::sync::Mutex::new(Vec::new());
    let stats = at_time(&store, &clock, reading)
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery| {
                let reader = &reader;
                let compared = &compared;
                async move {
                    let row = delivery.row().clone();
                    let fresh = fresh_entry(reader, row.id).await;
                    assert_eq!(row.processing_started_at, Some(at(60, 3)));
                    compared.lock().expect("compared").push((row, fresh));
                    send(delivery).await
                }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.claimed, 5);
    for (claimed, fresh) in compared.into_inner().expect("compared") {
        assert_eq!(claimed, fresh, "the claimed row is the stored row");
    }
    reader.close().await.expect("close");
    database.cleanup().await;
}

/// `2016-12-31T23:59:60` plus `nanos` nanoseconds: inside the leap second at the end of 2016,
/// in chrono's representation (sub-second nanoseconds of a billion or more).
fn leap_second(nanos: u32) -> DateTime<Utc> {
    chrono::NaiveDate::from_ymd_opt(2016, 12, 31)
        .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_000_000_000 + nanos))
        .expect("leap second")
        .and_utc()
}

/// Requests with `next_attempt_at` or `now` inside a leap second (its first and last nanosecond
/// and one between) are refused with `LeapSecond` for that field, through `create_in` in a
/// transaction of its own (`enqueue`) and in one the test owns.
async fn leap_second_requests_are_refused(
    store: &MailOutboxStore,
    db: &DatabaseConnection,
    before: DateTime<Utc>,
) {
    let refused = |error: MailOutboxStoreError, field: MailOutboxField| {
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry {
                    field: f,
                    problem: MailOutboxFieldProblem::Timestamp(TimestampProblem::LeapSecond),
                }
                    if f == field
            ),
            "{error:?}"
        );
    };
    for leap in [
        leap_second(0),
        leap_second(123_456_000),
        leap_second(999_999_999),
    ] {
        let error = enqueue(
            store,
            db,
            MailOutboxCreate {
                next_attempt_at: leap,
                ..request("leap@example.com", before)
            },
        )
        .await
        .expect_err("a leap-second next attempt");
        refused(error, MailOutboxField::NextAttemptAt);
        let error = enqueue(
            store,
            db,
            MailOutboxCreate {
                next_attempt_at: before,
                ..request("leap@example.com", leap)
            },
        )
        .await
        .expect_err("a leap-second now");
        refused(error, MailOutboxField::Now);
        let txn = transaction::begin(db).await.expect("begin");
        let error = store
            .create_in(&txn, request("leap@example.com", leap))
            .await
            .expect_err("a leap-second create_in");
        refused(error, MailOutboxField::NextAttemptAt);
        transaction::commit(txn).await.expect("commit");
    }
}

/// No timestamp inside a leap second is written, on every backend: they store it differently
/// (`SQLite` keeps `23:59:60`, `PostgreSQL` stores the next second, `MySQL` refuses it), so no
/// returned value could equal a later read everywhere. A request carrying one, as
/// `next_attempt_at` or `now`, at the leap second's first and last nanosecond, is refused with
/// `LeapSecond` before anything is written, through `create_in` in a transaction of its own
/// (`enqueue`) and in one the test owns; the nanosecond before it is stored as
/// `23:59:59.999999`. A `Clock` set inside it reads `23:59:59.999999` (the guarantee every clock
/// keeps, so the store no longer holds it itself): the claim and the sent mark write that, the
/// claim deadline counts from it, the claimed row equals a fresh read, and a row due at the next
/// second is not claimed early.
async fn leap_seconds_are_refused_or_held(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect_with(&ready_at(&database.db, &clock).await, instance())
        .expect("store");
    let before = utc("2016-12-31T23:59:59.999999Z");
    let next_second = utc("2017-01-01T00:00:00Z");
    leap_second_requests_are_refused(&store, &database.db, before).await;
    assert_eq!(count_rows(&database.db, TABLE).await, 0);

    // The nanosecond before the leap second is an ordinary time.
    let last_nano = utc("2016-12-31T23:59:59.999999999Z");
    let due = enqueue(&store, &database.db, request("due@example.com", last_nano))
        .await
        .expect("create")
        .created();
    assert_eq!(due.next_attempt_at, before);
    let early = enqueue(
        &store,
        &database.db,
        MailOutboxCreate {
            next_attempt_at: next_second,
            ..request("early@example.com", before)
        },
    )
    .await
    .expect("create")
    .created();
    let reader = database.second_connection().await;
    assert_eq!(fresh_entry(&reader, due.id).await, due);
    assert_eq!(fresh_entry(&reader, early.id).await, early);

    let compared = std::sync::Mutex::new(Vec::new());
    let stats = at_time(&store, &clock, leap_second(123_456_789))
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery| {
                let reader = &reader;
                let compared = &compared;
                async move {
                    let row = delivery.row().clone();
                    let fresh = fresh_entry(reader, row.id).await;
                    compared.lock().expect("compared").push((row, fresh));
                    send(delivery).await
                }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    let compared = compared.into_inner().expect("compared");
    assert_eq!(compared.len(), 1);
    for (claimed, fresh) in compared {
        assert_eq!(claimed.id, due.id);
        assert_eq!(claimed.processing_started_at, Some(before));
        assert_eq!(
            claimed.claim_stale_at,
            Some(before + takeover_window()),
            "the claim deadline counts from the held reading"
        );
        assert_eq!(claimed, fresh, "the claimed row is the stored row");
    }
    let sent = fresh_entry(&reader, due.id).await;
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(sent.sent_at, Some(before));
    assert_eq!(sent.updated_at, before);
    assert_eq!(fresh_entry(&reader, early.id).await, early, "not due yet");
    reader.close().await.expect("close");
    database.cleanup().await;
}

/// A product `Clock` that returns a leap second breaks the contract: the dispatch refuses the
/// reading with `MailOutboxStoreError::Clock` instead of holding it, and writes nothing.
async fn a_contract_breaking_clock_fails_the_dispatch(backend: Backend) {
    struct Broken;
    impl Clock for Broken {
        fn now(&self) -> DateTime<Utc> {
            leap_second(0)
        }
    }

    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db)
            .await
            .expect("migrate")
            .with_clock(Arc::new(Broken)),
        instance(),
    )
    .expect("store");
    let due = enqueue(
        &store,
        &database.db,
        request("due@example.com", utc("2016-12-31T23:59:59Z")),
    )
    .await
    .expect("create")
    .created();
    let error = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect_err("a contract-breaking clock");
    assert!(
        matches!(
            error,
            TestDispatchError::Store(MailOutboxStoreError::Clock(TimestampProblem::LeapSecond))
        ),
        "{error:?}"
    );
    assert_eq!(
        fresh_entry(&database.db, due.id).await,
        due,
        "nothing written"
    );
    database.cleanup().await;
}

/// The dispatch clock steps back an hour (an NTP step, a VM migration; #219). Every comparison
/// is against stored timestamps, so a backward step only delays: a retry row is not claimed
/// before its `next_attempt_at`, a processing row is not taken over before its claim deadline,
/// and no difference is fed to anything that panics or wraps. Time moving forward again resumes
/// both.
async fn a_clock_stepping_backwards_claims_and_takes_over_nothing_early(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let start = instant();
    let (store, clock) = dispatcher(&database.db, start).await;
    // A dispatcher whose clock stays at `start` while `clock` steps back.
    let (steady, _steady_clock) = dispatcher(&database.db, start).await;
    let retry = enqueue(&store, &database.db, request("retry@example.com", start))
        .await
        .expect("row")
        .created();
    let config = threshold_config();
    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |_delivery| async { Err::<(), _>(TestDispatchError::Delivery) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.retried), (1, 1));
    let retry_due = start
        + Duration::seconds(
            MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).retry_delay_secs(1),
        );

    // A row claimed at `start` whose delivery is still running while the clock steps back.
    let stuck = enqueue(&store, &database.db, request("stuck@example.com", start))
        .await
        .expect("row")
        .created();
    let (store_ref, clock_ref, config_ref) = (&store, &clock, &config);
    let seen = std::sync::Mutex::new(Vec::new());
    let seen_ref = &seen;
    steady
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| async move {
                if delivery.row().id == stuck.id {
                    clock_ref.advance(Duration::hours(-1));
                    let pass = store_ref
                        .dispatch_due(
                            config_ref,
                            &memory_sender(),
                            send,
                            |_context, _attempt, _subject| async {},
                            |_context, _attempt, _error| async {},
                        )
                        .await
                        .expect("dispatch behind");
                    seen_ref.lock().expect("seen").push(pass.claimed);
                }
                send(delivery).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(
        seen.into_inner().expect("seen"),
        [0],
        "an hour behind: the retry is not due and the processing row is not stale"
    );
    assert_eq!(
        fresh_entry(&database.db, retry.id).await.status,
        MailOutboxStatus::Retry
    );
    assert_eq!(
        fresh_entry(&database.db, stuck.id).await.status,
        MailOutboxStatus::Sent
    );

    // Forward again: the retry is due exactly when it was scheduled.
    clock.set(retry_due - TICK);
    assert_eq!(
        claimed_at(&store, &clock, clock.now()).await,
        0,
        "a tick before the retry"
    );
    clock.set(retry_due);
    assert_eq!(
        claimed_at(&store, &clock, clock.now()).await,
        1,
        "exactly at the retry"
    );
    database.cleanup().await;
}

/// A failure after the insert cannot fail the create, because nothing after the insert touches
/// the database (#211): a read-back failure used to report a queued mail as failed. The create
/// is paused right after its insert (`mail_outbox_create.after_insert`), and the test, in the
/// same transaction, reads the inserted row and deletes it: from then on a read-back finds no
/// row. The create still returns its entry, and the entry is the row the insert wrote.
async fn a_failure_after_the_insert_cannot_fail_the_create(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&database.db).await.expect("migrate"),
        instance(),
    )
    .expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: key("once:1"),
        ..request("once@example.com", at(30, 0))
    };

    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("mail_outbox_create.after_insert")
        .expect("arm");
    let txn = std::sync::Arc::new(transaction::begin(&database.db).await.expect("begin"));
    let (writer, writer_txn) = (store.clone(), txn.clone());
    let create = scenario.spawn("create", async move {
        writer.create_in(writer_txn.as_ref(), mail).await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    let id = txn
        .query_one_raw(Statement::from_string(
            txn.get_database_backend(),
            format!("SELECT id FROM {TABLE} WHERE idempotency_key = 'once:1'"),
        ))
        .await
        .expect("read the inserted row's id")
        .expect("the insert wrote the row")
        .try_get_by_index::<i64>(0)
        .expect("id");
    let written = fresh_entry(txn.as_ref(), id).await;
    txn.execute_sql(&format!("DELETE FROM {TABLE} WHERE id = {id}"))
        .await
        .expect("delete the inserted row");
    assert_eq!(
        count_rows(txn.as_ref(), TABLE).await,
        0,
        "a read-back finds no row"
    );
    paused.release();
    let created = create.join().await.expect("create task");
    after_insert.disarm();
    let txn = std::sync::Arc::into_inner(txn).expect("the create released the transaction");
    transaction::rollback(txn).await.expect("rollback");

    let entry = created
        .unwrap_or_else(|error| {
            panic!("the queued mail was reported as failed: {error:?}");
        })
        .created();
    assert_eq!(entry, written, "the entry is the row the insert wrote");
    database.cleanup().await;
}

/// The columns the fencing tests compare, read with SQL.
#[derive(Debug, PartialEq, Eq)]
struct StoredRow {
    status: String,
    attempt_count: i32,
    processing_started_at: Option<DateTime<Utc>>,
    payload_json: String,
}

async fn stored_row(database: &TestDatabase, id: i64) -> StoredRow {
    let row = database
        .db
        .query_one_raw(Statement::from_string(
            database.backend(),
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

/// The product error of the dispatch test: a store failure or a failed delivery.
#[derive(Debug)]
enum TestDispatchError {
    Store(MailOutboxStoreError),
    Delivery,
    Send(MailDeliveryError),
}

impl From<MailOutboxStoreError> for TestDispatchError {
    fn from(error: MailOutboxStoreError) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for TestDispatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Delivery => formatter.write_str("smtp down"),
            Self::Send(error) => error.fmt(formatter),
        }
    }
}

// --- Adoption of the legacy table -------------------------------------------------------------

/// A shipped product migration creating the legacy table with the frozen builders.
struct LegacyMailOutbox;

impl MigrationName for LegacyMailOutbox {
    fn name(&self) -> &'static str {
        "m20260101_000001_mail_outbox"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for LegacyMailOutbox {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_mail_outbox_table(
                manager.get_database_backend(),
            ))
            .await?;
        for index in [
            legacy::create_mail_outbox_due_index(),
            legacy::create_mail_outbox_processing_index(),
            legacy::create_mail_outbox_sent_at_index(),
        ] {
            manager.create_index(index).await?;
        }
        Ok(())
    }
}

/// The adoption migration.
struct ImportMailOutbox;

impl MigrationName for ImportMailOutbox {
    fn name(&self) -> &'static str {
        "m20261204_000001_import_mail_outbox"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for ImportMailOutbox {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().run(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyMailOutbox)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyMailOutbox), Box::new(ImportMailOutbox)]
    }
}

async fn adopt(
    db: &DatabaseConnection,
) -> Result<aster_forge_db::ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<Adopted>(db, ForgeMigrations::new().extend(migrations()), &lock())
        .await
}

/// A fresh install: the legacy migration creates an empty table, the import drops it, and the
/// first row gets id 1.
async fn adoption_on_a_fresh_install(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = adopt(&database.db).await.expect("fresh install");
    assert!(!has_table(&database.db, "mail_outbox").await);
    let store = MailOutboxStore::connect_with(&ready, instance()).expect("store");
    assert_eq!(
        enqueue(
            &store,
            &database.db,
            request("first@example.com", SystemClock.now())
        )
        .await
        .expect("write")
        .created()
        .id,
        1
    );
    database.cleanup().await;
}

/// Imported rows carry the key `legacy:<id>` and the digest of the row as imported: the same
/// request under that key finds the row, any other request conflicts.
async fn imported_rows_keep_their_requests(store: &MailOutboxStore, db: &DatabaseConnection) {
    for id in [3, 7, 40] {
        assert_eq!(
            fresh_entry(db, id).await.idempotency_key,
            key(&format!("legacy:{id}"))
        );
    }
    let legacy_request = MailOutboxCreate {
        idempotency_key: key("legacy:3"),
        template_code: MailTemplateCode::new("login_email_code"),
        to_address: "legacy3@example.com".to_owned(),
        to_name: None,
        payload_json: StoredMailPayload::from("{}".to_owned()),
        next_attempt_at: at(3, 7),
        now: SystemClock.now(),
    };
    assert_eq!(
        enqueue(store, db, legacy_request.clone())
            .await
            .expect("the imported request"),
        MailOutboxCreateOutcome::AlreadyPresent(fresh_entry(db, 3).await)
    );
    assert!(matches!(
        enqueue(
            store,
            db,
            MailOutboxCreate {
                to_address: "someone-else@example.com".to_owned(),
                ..legacy_request
            },
        )
        .await,
        Err(MailOutboxStoreError::IdempotencyConflict)
    ));
    assert_eq!(count_rows(db, TABLE).await, 3, "nothing written");
}

/// An upgrade moves pending, processing and sent rows with their ids, drops the legacy table, and
/// new rows get ids past the imported ones. An imported processing row has no claim deadline: its
/// dispatcher stopped before the hard cutover, so the first dispatch claims it at once.
async fn adoption_moves_rows_and_ids(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(db, None).await.expect("legacy schema");
    for (id, status) in [(3, "pending"), (7, "processing"), (40, "sent")] {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new("mail_outbox"))
            .columns(
                [
                    "id",
                    "template_code",
                    "to_address",
                    "payload_json",
                    "status",
                    "attempt_count",
                    "next_attempt_at",
                    "created_at",
                    "updated_at",
                ]
                .map(Alias::new),
            )
            .values_panic([
                i64::from(id).into(),
                "login_email_code".into(),
                format!("legacy{id}@example.com").into(),
                "{}".into(),
                status.into(),
                0.into(),
                at(i64::from(id), 7).into(),
                at(i64::from(id), 7).into(),
                at(i64::from(id), 7).into(),
            ]);
        db.execute(&insert).await.expect("seed legacy row");
    }
    let store =
        MailOutboxStore::connect_with(&adopt(db).await.expect("adopt"), instance()).expect("store");
    assert!(!has_table(db, "mail_outbox").await);
    assert_eq!(count_rows(db, TABLE).await, 3);
    assert_eq!(
        store.count_active().await.expect("count"),
        1,
        "the pending row"
    );
    let processing = fresh_entry(db, 7).await;
    assert_eq!(
        (processing.status, processing.claim_stale_at),
        (MailOutboxStatus::Processing, None),
        "an imported claim has no deadline"
    );
    imported_rows_keep_their_requests(&store, db).await;
    // Imported rows start at state version 0, and the first claim fences them like any other.
    // The imported row's code, written by a product's enum, reads back and delivers unchanged.
    let delivered = std::sync::Mutex::new(Vec::new());
    let stats = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery: Delivery| {
                delivered
                    .lock()
                    .expect("delivered")
                    .push((delivery.row().id, delivery.row().template_code.clone()));
                send(delivery)
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch the imported row");
    assert_eq!((stats.claimed, stats.sent), (2, 2));
    assert_eq!(
        *delivered.lock().expect("delivered"),
        [
            (3, MailTemplateCode::new("login_email_code")),
            (7, MailTemplateCode::new("login_email_code"))
        ]
    );
    let next = enqueue(&store, db, request("after@example.com", SystemClock.now()))
        .await
        .expect("new row")
        .created()
        .id;
    assert!(next > 40, "new ids continue past the imported ones: {next}");
    database.cleanup().await;
}

/// A legacy row whose derived key `legacy:<id>` is already taken by a row the store created is
/// refused before anything is written: the legacy table stays as it was (no column added), the
/// Forge row is unchanged.
async fn adoption_refuses_a_taken_legacy_key(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    // The legacy schema and the Forge table, before the adoption migration runs.
    let store = MailOutboxStore::connect_with(
        &run_product_migrations::<PreAdoption>(
            db,
            ForgeMigrations::new().extend(migrations()),
            &lock(),
        )
        .await
        .expect("pre-adoption"),
        instance(),
    )
    .expect("store");
    let taken = enqueue(
        &store,
        db,
        MailOutboxCreate {
            idempotency_key: key("legacy:7"),
            ..request("product@example.com", at(0, 0))
        },
    )
    .await
    .expect("a product row under the legacy key")
    .created();
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new("mail_outbox"))
        .columns(
            [
                "id",
                "template_code",
                "to_address",
                "payload_json",
                "status",
                "attempt_count",
                "next_attempt_at",
                "created_at",
                "updated_at",
            ]
            .map(Alias::new),
        )
        .values_panic([
            7_i64.into(),
            "login_email_code".into(),
            "legacy7@example.com".into(),
            "{}".into(),
            "pending".into(),
            0.into(),
            at(7, 0).into(),
            at(7, 0).into(),
            at(7, 0).into(),
        ]);
    db.execute(&insert).await.expect("seed legacy row");
    // The import a product's adoption migration runs, called directly to see its typed error.
    let error = legacy::import()
        .run(&SchemaManager::new(db))
        .await
        .expect_err("the taken key is refused");
    assert!(
        matches!(
            &error,
            aster_forge_db_migration::legacy::LegacyImportError::Conflicts { key, rows: 1, .. }
                if key == &["idempotency_key".to_owned()]
        ),
        "{error:?}"
    );
    assert!(has_table(db, "mail_outbox").await, "the legacy table stays");
    let manager = SchemaManager::new(db);
    for column in ["idempotency_key", "request_digest"] {
        assert!(
            !manager
                .has_column("mail_outbox", column)
                .await
                .expect("column check"),
            "the legacy table is never altered: {column}"
        );
    }
    assert_eq!(count_rows(db, TABLE).await, 1);
    assert_eq!(fresh_entry(db, taken.id).await, taken);
    database.cleanup().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    the_mail_set_makes_the_store_ready(backend).await;
    without_the_mail_set_the_table_is_missing(backend).await;
    a_dropped_column_fails_startup_with_that_column(backend).await;
    extending_mail_twice_is_refused(backend).await;
    unknown_mail_history_is_refused(backend).await;
    facade_round_trip(backend).await;
    invalid_requests_write_nothing(backend).await;
    create_in_follows_the_product_transaction(backend).await;
    the_same_request_twice_is_one_row(backend).await;
    a_different_request_under_a_taken_key_conflicts(backend).await;
    a_request_rebuilt_at_another_time_is_already_present(backend).await;
    keys_differing_in_case_are_distinct(backend).await;
    a_retry_after_a_lost_response_finds_the_row(backend).await;
    concurrent_creates_of_one_request_queue_one_row(backend).await;
    #[cfg(feature = "database-container-tests")]
    if !matches!(backend, Backend::Sqlite) {
        a_retry_in_an_older_snapshot_finds_the_row(backend).await;
    }
    dispatch_marks_sent_and_retry(backend).await;
    every_delivery_of_a_row_carries_its_message_id(backend).await;
    a_delivery_that_did_not_send_is_not_marked_sent(backend).await;
    a_product_template_code_round_trips(backend).await;
    a_stored_code_breaking_the_rules_fails_the_listing(backend).await;
    a_row_is_due_exactly_at_its_next_attempt(backend).await;
    a_processing_row_is_taken_over_exactly_when_stale(backend).await;
    a_takeover_waits_for_the_claimants_own_deadline(backend).await;
    a_delayed_claim_takes_its_deadline_from_after_the_lock(backend).await;
    a_claim_without_a_send_timeout_left_is_released_unsent(backend).await;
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
    a_failure_after_the_insert_cannot_fail_the_create(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_moves_rows_and_ids(backend).await;
    adoption_refuses_a_taken_legacy_key(backend).await;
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

/// The release schema snapshot of the outbox table (`schema/<backend>/aster_forge_mail_outbox.sql`,
/// #169): it matches what the set creates, and released entries never change. Regenerate with
/// `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let current = TestDatabase::new(backend).await;
    let released = TestDatabase::new(backend).await;
    aster_forge_db_migration::test_support::assert_schema_snapshot(
        &current.db,
        &released.db,
        [aster_forge_mail::migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current.cleanup().await;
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
