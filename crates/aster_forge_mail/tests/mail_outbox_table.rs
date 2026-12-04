//! The mail outbox table through its public API, on every backend (`SQLite` always; `PostgreSQL`
//! and `MySQL` with `database-container-tests`). Tables are created only by this crate's
//! migrations, through `run_product_migrations`.
//!
//! - **Startup contract**: the mail set yields a `ForgeReady` the store connects from; without
//!   it, or with a column missing, startup fails naming exactly the gap; extending the domain
//!   twice is refused before any database access; history entries the build does not know are
//!   refused as unknown.
//! - **Facade**: a round trip at the field limits, invalid requests, `create_in` following the
//!   product transaction, and a dispatch pass end to end.
//! - **Injected clock**: a row is due exactly at `next_attempt_at` and a processing row can be
//!   taken over exactly `processing_stale_secs` after its claim, each a tick either side.
//! - **Claim fencing** (#204): a claimant whose row was taken over cannot mark it sent, retry or
//!   failed, and a row retried after a dispatcher listed it is not claimed from that listing,
//!   which would deliver it with a stale attempt count. (Fencing rejects a stale claim's outcome;
//!   it cannot recall a delivery that claim already started.) Interleavings are driven by the
//!   injected clock and `Notify` hand-offs between two dispatch passes, never by sleeps.
//! - **Adoption**: the legacy `mail_outbox` table imported by `legacy::import()`.

mod common;

use aster_forge_db::schema::{
    ForgeStore, SchemaCheckError, SchemaGap, SchemaPreflight, SchemaPreflightError,
};
use aster_forge_db::transaction;
use aster_forge_db_migration::{
    FORGE_MIGRATION_TABLE, ForgeMigrations, ForgeMigrationsAssemblyError, ForgeMigrationsError,
    run_product_migrations,
};
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, DOMAIN, DispatchStats, MailOutboxClock, MailOutboxCreate,
    MailOutboxDispatchConfig, MailOutboxField, MailOutboxFieldProblem, MailOutboxRetryPolicy,
    MailOutboxStatus, MailOutboxStore, MailOutboxStoreError, MailTemplateCode, StoredMailPayload,
    legacy, migrations,
};
use chrono::{DateTime, Duration, Utc};
use common::{Backend, NoProduct, TestDatabase, at, lock, migrate_mail};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;
use tokio::sync::Notify;

const TABLE: &str = "aster_forge_mail_outbox";

fn request(to_address: &str, now: DateTime<Utc>) -> MailOutboxCreate {
    MailOutboxCreate {
        template_code: MailTemplateCode::new("login_email_code"),
        to_address: to_address.to_owned(),
        to_name: Some("Operator".to_owned()),
        payload_json: StoredMailPayload::from(r#"{"code":"123456"}"#.to_owned()),
        next_attempt_at: now,
        now,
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

async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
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
    let store = MailOutboxStore::connect(&ready).expect("store");
    store
        .create(request("operator@example.com", Utc::now()))
        .await
        .expect("write");
    assert_eq!(store.count_active().await.expect("count"), 1);
    let preflight = SchemaPreflight::new(&database.db)
        .require::<MailOutboxStore>()
        .run()
        .await
        .expect("preflight");
    MailOutboxStore::connect(&preflight).expect("store from the preflight");
    database.cleanup().await;
}

/// Without the mail set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
async fn without_the_mail_set_the_table_is_missing(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let ready = run_product_migrations::<NoProduct>(&database.db, ForgeMigrations::new(), &lock())
        .await
        .expect("no domain");
    let error = MailOutboxStore::connect(&ready).expect_err("mail not extended");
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
        .execute_unprepared(&format!("ALTER TABLE {TABLE} DROP COLUMN last_error"))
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
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let address = format!("{}@example.com", long("a", 255 - "@example.com".len()));
    // A product's own code at the column's width.
    let code = format!("share_notice_{}", long("x", 64 - "share_notice_".len()));
    let full = MailOutboxCreate {
        template_code: MailTemplateCode::parse(&code).expect("64-byte code"),
        to_address: address.clone(),
        to_name: Some(long("Name ", 255)),
        payload_json: StoredMailPayload::from(format!("{{\"text\":\"{}\"}}", long("p", 60_000))),
        next_attempt_at: at(90, 1),
        now: at(0, 2),
    };
    let entry = store.create(full.clone()).await.expect("create");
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
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let now = Utc::now();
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
        let error = store.create(invalid).await.expect_err("invalid");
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

/// `create_in` commits and rolls back with the product's transaction, taken as the transaction
/// itself or lent through a `TransactionRef` (as `aster_forge_auth`'s witness lends it).
async fn create_in_follows_the_product_transaction(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let txn = transaction::begin(&database.db).await.expect("begin");
    store
        .create_in(&txn, request("rolled-back@example.com", Utc::now()))
        .await
        .expect("write");
    store
        .create_in(
            &transaction::TransactionRef::new(&txn),
            request("lent-rolled-back@example.com", Utc::now()),
        )
        .await
        .expect("write through the lent transaction");
    transaction::rollback(txn).await.expect("rollback");
    assert_eq!(count_rows(&database.db, TABLE).await, 0);

    let txn = transaction::begin(&database.db).await.expect("begin");
    let entry = store
        .create_in(&txn, request("committed@example.com", Utc::now()))
        .await
        .expect("write");
    let lent = store
        .create_in(
            &transaction::TransactionRef::new(&txn),
            request("lent-committed@example.com", Utc::now()),
        )
        .await
        .expect("write through the lent transaction");
    transaction::commit(txn).await.expect("commit");
    assert_eq!(count_rows(&database.db, TABLE).await, 2);
    assert_eq!(entry.to_address, "committed@example.com");
    assert_eq!(lent.to_address, "lent-committed@example.com");
    database.cleanup().await;
}

/// One dispatch pass: the delivered row is marked sent with its payload cleared, the failing one
/// goes to retry with the delivery error; neither stays due.
async fn dispatch_marks_sent_and_retry(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let due = Utc::now() - Duration::seconds(5);
    let sent = store
        .create(request("ok@example.com", due))
        .await
        .expect("row");
    store
        .create(request("down@example.com", due))
        .await
        .expect("row");
    let config = MailOutboxDispatchConfig::new(
        20,
        60,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    );
    let stats = store
        .dispatch_due(
            &aster_forge_mail::SystemMailOutboxClock,
            &config,
            |row| async move {
                if row.to_address == "ok@example.com" {
                    assert_eq!(row.payload_json.as_ref(), r#"{"code":"123456"}"#);
                    Ok("Subject".to_owned())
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

/// A product code outside the codes Forge used to enumerate goes through enqueue, claim and
/// delivery unchanged, and is stored as written.
async fn a_product_template_code_round_trips(backend: Backend) {
    const QUOTA_WARNING: MailTemplateCode = MailTemplateCode::new("quota_warning_90");
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let row = store
        .create(MailOutboxCreate {
            template_code: QUOTA_WARNING,
            ..request("quota@example.com", Utc::now() - Duration::seconds(1))
        })
        .await
        .expect("row");
    assert_eq!(
        stored_template_code(&database, row.id).await,
        "quota_warning_90"
    );
    let delivered = std::sync::Mutex::new(Vec::new());
    let sent = std::sync::Mutex::new(Vec::new());
    let stats = store
        .dispatch_due(
            &aster_forge_mail::SystemMailOutboxClock,
            &threshold_config(),
            |row| async {
                delivered.lock().expect("delivered").push(row.template_code);
                Ok::<_, TestDispatchError>("Subject".to_owned())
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
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let row = store
        .create(request(
            "tampered@example.com",
            Utc::now() - Duration::seconds(1),
        ))
        .await
        .expect("row");
    database
        .db
        .execute_unprepared(&format!(
            "UPDATE {TABLE} SET template_code = 'Login-Code' WHERE id = {}",
            row.id
        ))
        .await
        .expect("tamper");
    let error = store
        .dispatch_due(
            &aster_forge_mail::SystemMailOutboxClock,
            &threshold_config(),
            |_row| async { Ok::<_, TestDispatchError>("Subject".to_owned()) },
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

/// A clock fixed at one instant: the tests' injected time.
struct At(DateTime<Utc>);

impl MailOutboxClock for At {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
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
        60,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    )
}

/// One pass at `clock` that delivers successfully; returns how many rows it claimed.
async fn claimed_at(store: &MailOutboxStore, clock: DateTime<Utc>) -> usize {
    store
        .dispatch_due(
            &At(clock),
            &threshold_config(),
            |_row| async { Ok::<_, TestDispatchError>("Subject".to_owned()) },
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
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let due = instant();
    store
        .create(MailOutboxCreate {
            now: due - Duration::seconds(1),
            ..request("due@example.com", due)
        })
        .await
        .expect("row");
    assert_eq!(claimed_at(&store, due - TICK).await, 0, "a tick early");
    // Exactly due: claimed, and the failed delivery is scheduled from this same instant.
    let failed_at = due;
    let stats = store
        .dispatch_due(
            &At(failed_at),
            &threshold_config(),
            |_row| async { Err::<String, _>(TestDispatchError::Delivery) },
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
        claimed_at(&store, retry_due - TICK).await,
        0,
        "a tick before the retry"
    );
    assert_eq!(
        claimed_at(&store, retry_due).await,
        1,
        "exactly at the retry"
    );
    assert_eq!(store.count_active().await.expect("count"), 0, "sent");
    database.cleanup().await;
}

/// A processing row can be taken over exactly `processing_stale_secs` after its claim on the
/// injected clock, not a tick before.
async fn a_processing_row_is_taken_over_exactly_when_stale(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let claimed = instant();
    store
        .create(request("stuck@example.com", claimed - Duration::seconds(1)))
        .await
        .expect("row");
    let stale = claimed + Duration::seconds(threshold_config().processing_stale_secs);
    let seen = std::sync::Mutex::new(Vec::new());
    let (store_ref, seen_ref) = (&store, &seen);
    let stats = store
        .dispatch_due(
            &At(claimed),
            &threshold_config(),
            // While this claim is still processing, a second dispatcher looks at the row.
            |_row| async move {
                let early = claimed_at(store_ref, stale - TICK).await;
                let takeover = claimed_at(store_ref, stale).await;
                seen_ref.lock().expect("seen").extend([early, takeover]);
                Ok::<_, TestDispatchError>("Subject".to_owned())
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
            60,
            1,
            MailOutboxRetryPolicy::new(max_attempts, DEFAULT_ERROR_MAX_LEN),
        )
    }

    fn delivery(self) -> Result<String, TestDispatchError> {
        match self {
            Self::Sent => Ok("Subject".to_owned()),
            Self::Retry | Self::Failed => Err(TestDispatchError::Delivery),
        }
    }
}

/// A row claimed by a first dispatcher at `claimed` is taken over by a second one at the stale
/// threshold while the first is still delivering. The first then finishes with `outcome`: its
/// mark writes nothing and the pass reports the lost claim, the row stays the takeover's claim
/// with its payload, and the takeover's own mark applies.
async fn a_taken_over_claim_cannot_overwrite_the_takeover(backend: Backend, outcome: FirstOutcome) {
    let database = TestDatabase::new(backend).await;
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let claimed = instant();
    let row = store
        .create(request(
            "contended@example.com",
            claimed - Duration::seconds(1),
        ))
        .await
        .expect("row");
    let takeover_at = claimed + Duration::seconds(threshold_config().processing_stale_secs);
    let (first_delivering, takeover_delivering, release_takeover) =
        (&Notify::new(), &Notify::new(), &Notify::new());

    let first = async {
        let stats = store
            .dispatch_due(
                &At(claimed),
                &outcome.config(),
                |_row| async {
                    first_delivering.notify_one();
                    takeover_delivering.notified().await;
                    outcome.delivery()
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
        let stats = store
            .dispatch_due(
                &At(takeover_at),
                &threshold_config(),
                |taken| async move {
                    assert_eq!(taken.processing_started_at, Some(takeover_at));
                    takeover_delivering.notify_one();
                    release_takeover.notified().await;
                    Ok::<_, TestDispatchError>("Subject".to_owned())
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
    let store = MailOutboxStore::connect(&migrate_mail(&database.db).await.expect("migrate"))
        .expect("store");
    let first_at = instant();
    let created = first_at - Duration::seconds(10);
    store
        .create(request("first@example.com", created))
        .await
        .expect("row");
    let contended = store
        .create(MailOutboxCreate {
            now: created + TICK,
            ..request("contended@example.com", created)
        })
        .await
        .expect("row");
    let policy = MailOutboxRetryPolicy::new(2, DEFAULT_ERROR_MAX_LEN);
    let config = MailOutboxDispatchConfig::new(20, 60, 1, policy.clone());
    // The second dispatcher's retry is due exactly at the first one's clock.
    let second_at = first_at - Duration::seconds(policy.retry_delay_secs(1));
    let deliveries = std::sync::Mutex::new(Vec::new());

    // Delivers `row` at `now`: records its attempt count and claim, and fails the contended row.
    let deliver = |row: aster_forge_mail::MailOutboxEntry, now: DateTime<Utc>| {
        assert_eq!(row.status, MailOutboxStatus::Processing, "the claimed row");
        assert_eq!(row.processing_started_at, Some(now), "the claimed row");
        if row.id == contended.id {
            deliveries
                .lock()
                .expect("deliveries")
                .push(row.attempt_count);
            Err(TestDispatchError::Delivery)
        } else {
            Ok("Subject".to_owned())
        }
    };

    let stats = store
        .dispatch_due(
            &At(first_at),
            &config,
            |row| async {
                if row.id != contended.id {
                    // While the first dispatcher delivers the first row, a second one with an
                    // earlier clock claims the contended row and fails it.
                    let second = store
                        .dispatch_due(
                            &At(second_at),
                            &config,
                            |row| async move { deliver(row, second_at) },
                            |_context, _attempt, _subject| async {},
                            |_context, _attempt, _error| async {},
                        )
                        .await
                        .expect("second dispatch");
                    assert_eq!((second.claimed, second.retried), (1, 1));
                }
                deliver(row, first_at)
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
            &At(first_at),
            &config,
            |row| async move { deliver(row, first_at) },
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
    assert_eq!(claimed_at(&store, first_at + Duration::days(1)).await, 0);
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
    let store = MailOutboxStore::connect(&ready).expect("store");
    assert_eq!(
        store
            .create(request("first@example.com", Utc::now()))
            .await
            .expect("write")
            .id,
        1
    );
    database.cleanup().await;
}

/// An upgrade moves pending and sent rows with their ids, drops the legacy table, and new rows
/// get ids past the imported ones.
async fn adoption_moves_rows_and_ids(backend: Backend) {
    let database = TestDatabase::new(backend).await;
    let db = &database.db;
    PreAdoption::up(db, None).await.expect("legacy schema");
    for (id, status) in [(3, "pending"), (40, "sent")] {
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
    let store = MailOutboxStore::connect(&adopt(db).await.expect("adopt")).expect("store");
    assert!(!has_table(db, "mail_outbox").await);
    assert_eq!(count_rows(db, TABLE).await, 2);
    assert_eq!(
        store.count_active().await.expect("count"),
        1,
        "the pending row"
    );
    // Imported rows start at state version 0, and the first claim fences them like any other.
    // The imported row's code, written by a product's enum, reads back and delivers unchanged.
    let delivered = std::sync::Mutex::new(Vec::new());
    let stats = store
        .dispatch_due(
            &aster_forge_mail::SystemMailOutboxClock,
            &threshold_config(),
            |row| {
                delivered
                    .lock()
                    .expect("delivered")
                    .push((row.id, row.template_code));
                async { Ok::<_, TestDispatchError>("Subject".to_owned()) }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch the imported row");
    assert_eq!((stats.claimed, stats.sent), (1, 1));
    assert_eq!(
        *delivered.lock().expect("delivered"),
        [(3, MailTemplateCode::new("login_email_code"))]
    );
    let next = store
        .create(request("after@example.com", Utc::now()))
        .await
        .expect("new row")
        .id;
    assert!(next > 40, "new ids continue past the imported ones: {next}");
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
    dispatch_marks_sent_and_retry(backend).await;
    a_product_template_code_round_trips(backend).await;
    a_stored_code_breaking_the_rules_fails_the_listing(backend).await;
    a_row_is_due_exactly_at_its_next_attempt(backend).await;
    a_processing_row_is_taken_over_exactly_when_stale(backend).await;
    for outcome in [
        FirstOutcome::Sent,
        FirstOutcome::Retry,
        FirstOutcome::Failed,
    ] {
        a_taken_over_claim_cannot_overwrite_the_takeover(backend, outcome).await;
    }
    a_retry_after_the_listing_does_not_lose_an_attempt(backend).await;
    adoption_on_a_fresh_install(backend).await;
    adoption_moves_rows_and_ids(backend).await;
}

#[tokio::test]
async fn sqlite_mail_outbox_table() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_mail_outbox_table() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_mail_outbox_table() {
    contract(Backend::MySql).await;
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
