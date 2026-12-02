//! Real-driver coverage for the mail outbox (delayed and superseding sends, correlation ids,
//! concurrent dispatchers) and the audit log correlation column and export pages.
//!
//! `SQLite` semantics are covered by the modules' unit tests; these tests prove the
//! `PostgreSQL`/`MySQL` paths: catalog schema checks, `MIN` aggregates over timestamps, row
//! locking between concurrent enqueues and claims, and keyset pages under the server collation.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use aster_forge_db::SchemaGap;
use aster_forge_db::audit_log::{
    AuditLogCreate, AuditLogDbStore, AuditLogFilters, AuditLogOrder, AuditLogSort,
    audit_log_export_snapshot, find_audit_log_export_page, find_audit_logs_page, record_audit_logs,
};
use aster_forge_db::interleave::Scenario;
use aster_forge_db::mail_outbox::{
    MailOutboxCreate, MailOutboxDbStore, MailOutboxEnqueued, enqueue_mail_in,
};
use aster_forge_db::schema::{audit_logs as audit_names, mail_outbox as mail_names};
use aster_forge_db::sort::SortOrder;
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::{DatabaseConfig, DbError, connect};
use aster_forge_db_migration::ForgeMigrator;
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, DispatchStats, MailOutboxClaim, MailOutboxDispatchConfig,
    MailOutboxRetryPolicy, MailOutboxStatus, MailSendPolicy, MailTemplateCode, StoredMailPayload,
};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use aster_forge_utils::correlation::CorrelationId;
use chrono::Utc;
use sea_orm_migration::MigratorTrait;
use sea_orm_migration::sea_orm::{self as sea_orm, ConnectionTrait, DatabaseConnection, Statement};
use tokio::sync::Notify;

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-db-mail-audit"))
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

/// The real Forge tables, created by their migration entries.
async fn migrate(db: &DatabaseConnection) {
    ForgeMigrator::up(db, None).await.expect("forge tables");
}

/// The column type the Forge entries give a binary key column.
fn binary_column(backend: sea_orm::DatabaseBackend, width: usize) -> String {
    if backend == sea_orm::DatabaseBackend::MySql {
        format!("varchar({width}) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin")
    } else {
        format!("varchar({width})")
    }
}

async fn reset(db: &DatabaseConnection) {
    for table in [mail_names::TABLE, audit_names::TABLE] {
        db.execute_unprepared(&format!("DELETE FROM {table}"))
            .await
            .expect("clear table");
    }
}

fn superseding(to: &str) -> MailOutboxCreate {
    MailOutboxCreate::new(
        MailTemplateCode::PasswordReset,
        to.to_string(),
        None,
        StoredMailPayload::from("{\"token\":\"t\"}".to_string()),
        Utc::now() - chrono::Duration::minutes(5),
    )
    .with_policy(MailSendPolicy::superseding(Duration::ZERO).expect("delay within the cap"))
}

fn config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        50,
        60,
        8,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    )
}

async fn dispatch(store: &MailOutboxDbStore, sent: &Arc<Mutex<Vec<i64>>>) -> DispatchStats {
    store
        .dispatch_due(
            &config(),
            |row| {
                let sent = Arc::clone(sent);
                async move {
                    sent.lock().unwrap().push(row.id);
                    Ok::<_, DbError>("subject".to_string())
                }
            },
            |_, _, _| async {},
            |_, _, _| async {},
        )
        .await
        .expect("dispatch")
}

/// The catalog check sees the current shape and names a missing column.
async fn assert_schema_checks(db: &DatabaseConnection) {
    let backend = db.get_database_backend();
    MailOutboxDbStore::new(db.clone())
        .verify_schema()
        .await
        .expect("current mail schema");
    AuditLogDbStore::new(db.clone())
        .verify_schema()
        .await
        .expect("current audit schema");

    // Mail: the claim token column (not indexed).
    db.execute_unprepared(&format!(
        "ALTER TABLE {} DROP COLUMN {}",
        mail_names::TABLE,
        mail_names::CLAIM_TOKEN
    ))
    .await
    .expect("drop column");
    let error = MailOutboxDbStore::new(db.clone())
        .verify_schema()
        .await
        .expect_err("missing column is reported");
    assert!(
        matches!(
            &error,
            DbError::SchemaOutdated(SchemaGap::Columns { table, columns })
                if *table == mail_names::TABLE && columns == &[mail_names::CLAIM_TOKEN]
        ),
        "{error}"
    );
    db.execute_unprepared(&format!(
        "ALTER TABLE {} ADD COLUMN {} {} NULL",
        mail_names::TABLE,
        mail_names::CLAIM_TOKEN,
        binary_column(backend, 36)
    ))
    .await
    .expect("restore column");

    // Audit: the correlation column, with its index.
    let drop_index = if backend == sea_orm::DatabaseBackend::MySql {
        format!(
            "DROP INDEX {} ON {}",
            audit_names::CORRELATION_CREATED_ID_INDEX,
            audit_names::TABLE
        )
    } else {
        format!("DROP INDEX {}", audit_names::CORRELATION_CREATED_ID_INDEX)
    };
    db.execute_unprepared(&drop_index)
        .await
        .expect("drop index");
    db.execute_unprepared(&format!(
        "ALTER TABLE {} DROP COLUMN {}",
        audit_names::TABLE,
        audit_names::CORRELATION_ID
    ))
    .await
    .expect("drop column");
    let error = AuditLogDbStore::new(db.clone())
        .verify_schema()
        .await
        .expect_err("missing column is reported");
    assert!(error.is_schema_outdated(), "{error}");
    assert!(
        error.to_string().contains(audit_names::CORRELATION_ID),
        "{error}"
    );
    // Restore the migrated shape, index included, for the later scenarios.
    db.execute_unprepared(&format!(
        "ALTER TABLE {} ADD COLUMN {} {} NULL",
        audit_names::TABLE,
        audit_names::CORRELATION_ID,
        binary_column(backend, 64)
    ))
    .await
    .expect("restore column");
    db.execute_unprepared(&format!(
        "CREATE INDEX {} ON {} ({}, {}, {})",
        audit_names::CORRELATION_CREATED_ID_INDEX,
        audit_names::TABLE,
        audit_names::CORRELATION_ID,
        audit_names::CREATED_AT,
        audit_names::ID
    ))
    .await
    .expect("restore correlation index");
    MailOutboxDbStore::new(db.clone())
        .verify_schema()
        .await
        .expect("restored mail schema");
}

async fn enqueue_in_transaction(db: DatabaseConnection, to: &'static str) -> MailOutboxEnqueued {
    with_transaction(&db, async |txn| enqueue_mail_in(txn, superseding(to)).await)
        .await
        .expect("enqueue")
}

/// `PostgreSQL` (READ COMMITTED), fixed interleaving: two enqueues for one recipient cannot see
/// each other's uncommitted rows, so neither supersedes the other; the older one commits, a
/// dispatcher lists it, and only then the newer one commits. The claim statement must refuse
/// the listed older row, and only the newer row is sent.
async fn assert_invisible_enqueues_send_once_postgres(db: &DatabaseConnection) {
    reset(db).await;
    let scenario = Scenario::new();
    let after_insert = scenario.arm("mail_outbox.after_insert").unwrap();
    let before_claim = scenario.arm("mail_outbox.before_claim").unwrap();

    // First enqueue: row inserted, transaction still open.
    let first = scenario.spawn(
        "first",
        enqueue_in_transaction(db.clone(), "alice@example.com"),
    );
    let first_paused = after_insert.reached().await.unwrap();
    // Second enqueue: its supersede cannot see the first row; it inserts and waits uncommitted.
    let second = scenario.spawn(
        "second",
        enqueue_in_transaction(db.clone(), "Alice@Example.com"),
    );
    let second_paused = after_insert.reached().await.unwrap();
    after_insert.disarm();
    // Let the first commit.
    first_paused.release();
    let first = first.join().await.unwrap();
    assert_eq!(first.superseded, 0);

    // A dispatcher lists the first row and stops before claiming it.
    let store = MailOutboxDbStore::new(db.clone());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = {
        let store = store.clone();
        let sent = Arc::clone(&sent);
        scenario.spawn("dispatcher", async move { dispatch(&store, &sent).await })
    };
    let claim_paused = before_claim.reached().await.unwrap();
    before_claim.disarm();
    // The second commits now; its own supersede never saw the first row.
    second_paused.release();
    let second = second.join().await.unwrap();
    assert_eq!(
        second.superseded, 0,
        "the first row was invisible to the second enqueue"
    );
    // The documented exception for overlapping enqueues: the second keeps its own due time
    // instead of inheriting the first's earlier one.
    assert!(second.due_at() >= first.due_at());
    claim_paused.release();
    let stats = dispatcher.join().await.unwrap();
    assert_eq!(stats.superseded, 1, "{stats:?}");
    assert_eq!(stats.sent, 0);
    dispatch(&store, &sent).await;
    assert_eq!(*sent.lock().unwrap(), vec![second.id()]);
    assert_eq!(status(db, first.id()).await, MailOutboxStatus::Superseded);
}

/// Reads one outbox row's status; tests inspect the table directly, products never do.
async fn status(db: &DatabaseConnection, id: i64) -> MailOutboxStatus {
    let raw: String = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT status FROM {} WHERE id = {id}", mail_names::TABLE),
        ))
        .await
        .expect("status query")
        .expect("status row")
        .try_get_by_index(0)
        .expect("status value");
    <MailOutboxStatus as sea_orm::ActiveEnum>::try_from_value(&raw).expect("known status")
}

/// Waits until a statement is blocked by the connection with id `holder`.
struct LockWaitProbe {
    holder_id: &'static str,
    /// `{holder}` is replaced by the holder's connection id.
    blocked_by_holder: &'static str,
    /// Server state printed when no wait is observed.
    diagnostics: &'static str,
}

const POSTGRES_PROBE: LockWaitProbe = LockWaitProbe {
    holder_id: "SELECT pg_backend_pid()::bigint",
    blocked_by_holder: "SELECT COUNT(*)::bigint FROM pg_stat_activity \
                            WHERE {holder} = ANY(pg_blocking_pids(pid))",
    diagnostics: "SELECT CONCAT_WS(' ', pid, state, wait_event_type, wait_event, \
                      pg_blocking_pids(pid)::text, left(query, 120)) \
                      FROM pg_stat_activity WHERE datname = current_database()",
};

/// `information_schema.innodb_trx` needs no `performance_schema` instrumentation: a waiting
/// transaction is `LOCK WAIT`. Any waiting transaction on this connection's database other than
/// the holder's counts; the database is private to the test.
const MYSQL_PROBE: LockWaitProbe = LockWaitProbe {
    holder_id: "SELECT CAST(CONNECTION_ID() AS SIGNED)",
    blocked_by_holder: "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.innodb_trx t \
                            JOIN information_schema.processlist p ON p.id = t.trx_mysql_thread_id \
                            WHERE t.trx_state = 'LOCK WAIT' AND p.db = DATABASE() \
                            AND t.trx_mysql_thread_id <> {holder}",
    diagnostics: "SELECT CONCAT_WS(' ', p.id, p.command, p.state, t.trx_state, \
                      t.trx_rows_locked, LEFT(t.trx_query, 120), LEFT(p.info, 120)) \
                      FROM information_schema.processlist p \
                      LEFT JOIN information_schema.innodb_trx t ON t.trx_mysql_thread_id = p.id \
                      WHERE p.db = DATABASE()",
};

async fn diagnostics(observer: &DatabaseConnection, probe: &LockWaitProbe) -> Vec<String> {
    observer
        .query_all_raw(Statement::from_string(
            observer.get_database_backend(),
            probe.diagnostics,
        ))
        .await
        .map_or_else(
            |error| vec![format!("diagnostics failed: {error}")],
            |rows| {
                rows.iter()
                    .map(|row| {
                        row.try_get_by_index::<Option<String>>(0)
                            .ok()
                            .flatten()
                            .unwrap_or_default()
                    })
                    .collect()
            },
        )
}

async fn scalar<C: ConnectionTrait>(db: &C, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .expect("scalar query")
        .expect("scalar row")
        .try_get_by_index::<i64>(0)
        .expect("scalar value")
}

/// Whether the contender was seen waiting on the holder's locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contention {
    /// Observed in the server's lock catalog while the holder was open.
    Waited,
    /// Finished while the holder was still open: the two did not conflict.
    Independent,
}

/// Runs `contender` while a product transaction that enqueued a superseding mail is still
/// open. Either `contender` is observed waiting on that transaction, or it finishes without
/// conflicting; then the transaction commits. A contender that does neither within 30 s fails
/// with the server's connection and transaction state. Returns the enqueue result,
/// `contender`'s output and which of the two happened; callers assert the invariant either way
/// and assert waiting only where the design needs it.
async fn while_enqueue_holds_locks<F, T>(
    db: &DatabaseConnection,
    observer: &DatabaseConnection,
    probe: &'static LockWaitProbe,
    contender: F,
) -> (MailOutboxEnqueued, T, Contention)
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: std::fmt::Debug + Send + 'static,
{
    // Each side is its own task on its own pooled connection, like two concurrent requests.
    let (holder_tx, holder_rx) = tokio::sync::oneshot::channel::<i64>();
    let release = Arc::new(Notify::new());
    let holder = tokio::spawn({
        let db = db.clone();
        let release = Arc::clone(&release);
        async move {
            with_transaction(&db, async |txn| {
                let connection = scalar(txn, probe.holder_id).await;
                let result = enqueue_mail_in(txn, superseding("Alice@Example.com")).await?;
                holder_tx
                    .send(connection)
                    .expect("coordinator waits for the holder");
                release.notified().await;
                Ok::<_, DbError>(result)
            })
            .await
        }
    });
    let holder_connection = holder_rx.await.expect("the holder enqueued");
    let mut contender = tokio::spawn(contender);
    let blocked_sql = probe
        .blocked_by_holder
        .replace("{holder}", &holder_connection.to_string());
    // The probe uses its own connection, outside the pool the two sides share.
    let outcome = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            tokio::select! {
                result = &mut contender => break Err(result),
                () = tokio::time::sleep(Duration::from_millis(20)) => {
                    if scalar(observer, &blocked_sql).await > 0 {
                        break Ok(());
                    }
                }
            }
        }
    })
    .await;
    let finished_early = match outcome {
        Ok(Ok(())) => None,
        Ok(Err(result)) => Some(result.expect("contender task")),
        Err(tokio::time::error::Elapsed { .. }) => panic!(
            "the contender neither waited on the holder (connection {holder_connection}) nor \
             finished: {:#?}",
            diagnostics(observer, probe).await
        ),
    };
    release.notify_one();
    let holder = tokio::time::timeout(Duration::from_secs(30), holder)
        .await
        .expect("the holder commits without a deadlock")
        .expect("holder task")
        .expect("the product enqueue commits");
    if let Some(contender) = finished_early {
        return (holder, contender, Contention::Independent);
    }
    let contender = tokio::time::timeout(Duration::from_secs(30), contender)
        .await
        .expect("the contender finishes without a deadlock")
        .expect("contender task");
    (holder, contender, Contention::Waited)
}

/// Statuses of the rows of one supersede key, oldest first.
async fn key_statuses(db: &DatabaseConnection, ids: &[i64]) -> Vec<MailOutboxStatus> {
    let mut statuses = Vec::new();
    for id in ids {
        statuses.push(status(db, *id).await);
    }
    statuses
}

/// Two overlapping enqueues for one key. Whether the second waits on the first's locks depends
/// on the engine's locking rules, so it is reported, not required. The invariant holds either
/// way: after both commit and the dispatcher runs, exactly the newest row is sent and the older
/// one is superseded, at enqueue (when the second saw it) or at claim (when it did not).
async fn assert_overlapping_enqueues_send_once(
    db: &DatabaseConnection,
    observer: &DatabaseConnection,
    probe: &'static LockWaitProbe,
) {
    reset(db).await;
    // The first enqueue is the one holding locks; the contender is the second enqueue.
    let (first, second, contention) = while_enqueue_holds_locks(
        db,
        observer,
        probe,
        enqueue_in_transaction(db.clone(), "alice@example.com"),
    )
    .await;
    assert!(second.id() > first.id());
    match contention {
        // A waiting supersede reads the committed first row and replaces it.
        Contention::Waited => assert_eq!(second.superseded, 1, "{contention:?}"),
        // An independent one could not see it; the dispatcher resolves it below.
        Contention::Independent => assert!(second.superseded <= 1, "{contention:?}"),
    }
    let store = MailOutboxDbStore::new(db.clone());
    let sent = Arc::new(Mutex::new(Vec::new()));
    dispatch(&store, &sent).await;
    dispatch(&store, &sent).await;
    assert_eq!(*sent.lock().unwrap(), vec![second.id()], "{contention:?}");
    assert_eq!(
        key_statuses(db, &[first.id(), second.id()]).await,
        [MailOutboxStatus::Superseded, MailOutboxStatus::Sent],
        "{contention:?}"
    );
}

/// A dispatcher claims an older row while a product transaction that superseded it (and
/// inserted the newer row) is still open. The enqueue holds the older row's lock, so the claim
/// of that row must wait (this is what the design needs: the same lock order on both sides
/// means a wait, never a deadlock); it then finds the row superseded. Only the newer row is
/// sent.
async fn assert_enqueue_and_claim_do_not_deadlock(
    db: &DatabaseConnection,
    observer: &DatabaseConnection,
    probe: &'static LockWaitProbe,
) {
    reset(db).await;
    let store = MailOutboxDbStore::new(db.clone());
    let older = store
        .enqueue(superseding("alice@example.com"))
        .await
        .unwrap();
    let older_id = older.id();
    let claim_store = store.clone();
    let claim = async move {
        let now = Utc::now();
        claim_store
            .claim(older_id, now, now - chrono::Duration::minutes(5))
            .await
            .expect("the claim does not fail")
    };
    let (newer, claim, contention) = while_enqueue_holds_locks(db, observer, probe, claim).await;
    assert_eq!(
        contention,
        Contention::Waited,
        "the claim must wait on the superseded row's lock: {claim:?}"
    );
    assert_eq!(newer.superseded, 1);
    assert!(
        matches!(claim, MailOutboxClaim::Skipped),
        "the older row was superseded while the claim waited: {claim:?}"
    );
    let sent = Arc::new(Mutex::new(Vec::new()));
    dispatch(&store, &sent).await;
    assert_eq!(*sent.lock().unwrap(), vec![newer.id()]);
    assert_eq!(
        key_statuses(db, &[older_id, newer.id()]).await,
        [MailOutboxStatus::Superseded, MailOutboxStatus::Sent]
    );
}

/// Several dispatchers poll the same due rows at once: every row is delivered exactly once.
async fn assert_concurrent_dispatchers_deliver_each_row_once(db: &DatabaseConnection) {
    reset(db).await;
    let store = MailOutboxDbStore::new(db.clone());
    let mut ids = Vec::new();
    for index in 0..40 {
        let enqueued = store
            .enqueue(
                MailOutboxCreate::new(
                    MailTemplateCode::LoginEmailCode,
                    format!("user{index}@example.com"),
                    None,
                    StoredMailPayload::from("{}".to_string()),
                    Utc::now() - chrono::Duration::minutes(1),
                )
                .with_correlation_id(Some(CorrelationId::parse(&format!("req-{index}")).unwrap())),
            )
            .await
            .expect("enqueue");
        ids.push(enqueued.id());
    }
    let sent = Arc::new(Mutex::new(Vec::new()));
    let correlations = Arc::new(Mutex::new(HashSet::new()));
    // Every dispatcher lists the same 40 rows before any of them claims one.
    let scenario = Scenario::new();
    let before_claim = scenario.arm("mail_outbox.before_claim").unwrap();
    let dispatchers: Vec<_> = (0..4)
        .map(|index| {
            let store = store.clone();
            let sent = Arc::clone(&sent);
            let correlations = Arc::clone(&correlations);
            scenario.spawn(&format!("dispatcher-{index}"), async move {
                store
                    .dispatch_due(
                        &config(),
                        |row| {
                            let sent = Arc::clone(&sent);
                            async move {
                                sent.lock().unwrap().push(row.id);
                                Ok::<_, DbError>("subject".to_string())
                            }
                        },
                        move |context, _, _| {
                            let correlations = Arc::clone(&correlations);
                            async move {
                                correlations
                                    .lock()
                                    .unwrap()
                                    .insert(context.correlation_id.unwrap().into_string());
                            }
                        },
                        |_, _, _| async {},
                    )
                    .await
                    .expect("dispatch")
            })
        })
        .collect();
    let mut paused = Vec::new();
    for _ in 0..4 {
        paused.push(before_claim.reached().await.unwrap());
    }
    before_claim.disarm();
    for hit in paused {
        hit.release();
    }
    let mut stats = Vec::new();
    for dispatcher in dispatchers {
        stats.push(dispatcher.join().await.unwrap());
    }
    let mut delivered = sent.lock().unwrap().clone();
    delivered.sort_unstable();
    assert_eq!(delivered, ids, "every row exactly once");
    assert_eq!(stats.iter().map(|stats| stats.sent).sum::<usize>(), 40);
    assert_eq!(correlations.lock().unwrap().len(), 40);
}

/// Delay inheritance and the next-due query aggregate timestamps on the server.
async fn assert_delay_and_next_due(db: &DatabaseConnection) {
    reset(db).await;
    let store = MailOutboxDbStore::new(db.clone());
    let now = Utc::now();
    let first = store
        .enqueue(
            MailOutboxCreate::new(
                MailTemplateCode::PasswordReset,
                "bob@example.com".to_string(),
                None,
                StoredMailPayload::from("{}".to_string()),
                now,
            )
            .with_policy(
                MailSendPolicy::superseding(Duration::from_mins(1)).expect("delay within the cap"),
            ),
        )
        .await
        .unwrap();
    let second = store
        .enqueue(
            MailOutboxCreate::new(
                MailTemplateCode::PasswordReset,
                "bob@example.com".to_string(),
                None,
                StoredMailPayload::from("{}".to_string()),
                now + chrono::Duration::seconds(30),
            )
            .with_policy(
                MailSendPolicy::superseding(Duration::from_mins(1)).expect("delay within the cap"),
            ),
        )
        .await
        .unwrap();
    assert_eq!(second.superseded, 1);
    let stored_first_due = first.due_at();
    // Backends store microseconds; compare at that precision.
    assert_eq!(
        second.due_at().timestamp_micros(),
        stored_first_due.timestamp_micros()
    );
    let next = store
        .next_due_in(now, 60)
        .await
        .unwrap()
        .expect("delayed row");
    assert!(
        next <= Duration::from_mins(1) && next > Duration::from_secs(59),
        "{next:?}"
    );
    assert_eq!(
        store
            .next_due_in(now + chrono::Duration::seconds(61), 60)
            .await
            .unwrap(),
        Some(Duration::ZERO),
        "an overdue row reports zero"
    );
}

/// The correlation column filters cursor queries and export pages, and keyset pages equal one
/// full ordered query under the server's own collation.
async fn assert_audit_correlation_and_export(db: &DatabaseConnection) {
    reset(db).await;
    let base = Utc::now() - chrono::Duration::hours(1);
    let requests: Vec<_> = (0..37_i64)
        .map(|index| AuditLogCreate {
            user_id: index % 4,
            action: ["login", "Logout", "update.x", "update-y"]
                [usize::try_from(index % 4).unwrap()]
            .to_string(),
            entity_type: if index % 2 == 0 { "user" } else { "team" }.to_string(),
            entity_id: Some(index % 5),
            entity_name: (index % 3 != 0).then(|| format!("Name {}", index % 6)),
            details: None,
            ip_address: (index % 4 != 0).then(|| format!("10.0.{}.1", index % 3)),
            user_agent: None,
            created_at: base + chrono::Duration::seconds(index / 3),
            correlation_id: (index % 9 == 0).then(|| CorrelationId::parse("req-x").unwrap()),
        })
        .collect();
    record_audit_logs(db, requests).await.unwrap();

    let correlated = AuditLogFilters {
        correlation_id: Some(CorrelationId::parse("req-x").unwrap()),
        ..AuditLogFilters::default()
    };
    assert_eq!(
        audit_log_export_snapshot(db, &correlated)
            .await
            .unwrap()
            .unwrap()
            .total,
        5
    );

    let filters = AuditLogFilters::default();
    let snapshot = audit_log_export_snapshot(db, &filters)
        .await
        .unwrap()
        .unwrap();
    for sort in [
        AuditLogSort::Id,
        AuditLogSort::CreatedAt,
        AuditLogSort::UserId,
        AuditLogSort::Action,
        AuditLogSort::EntityType,
        AuditLogSort::EntityName,
        AuditLogSort::IpAddress,
    ] {
        for direction in [SortOrder::Asc, SortOrder::Desc] {
            let order = AuditLogOrder {
                sort,
                order: direction,
            };
            let full: Vec<i64> =
                find_audit_log_export_page(db, &filters, order, snapshot, None, 1_000)
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.id)
                    .collect();
            assert_eq!(full.len(), 37);
            let mut paged = Vec::new();
            let mut cursor = None;
            // 37 rows in pages of 4: ten non-empty pages, then an empty one. A cursor that
            // stops advancing fails here instead of looping.
            for _ in 0..=10 {
                let page =
                    find_audit_log_export_page(db, &filters, order, snapshot, cursor.as_ref(), 4)
                        .await
                        .unwrap();
                if page.is_empty() {
                    break;
                }
                paged.extend(page.iter().map(|row| row.id));
                cursor = page.last().cloned();
            }
            assert_eq!(paged, full, "{order:?}");
            // Offset pages of the admin listing follow the same total order.
            let mut listed = Vec::new();
            for page_index in 0..10 {
                let page = find_audit_logs_page(db, &filters, order, 4, page_index * 4)
                    .await
                    .unwrap();
                assert_eq!(page.total, 37);
                listed.extend(page.items.iter().map(|entry| entry.id));
            }
            assert_eq!(listed, full, "offset pages: {order:?}");
            let unique: HashSet<i64> = paged.iter().copied().collect();
            assert_eq!(
                unique.len(),
                paged.len(),
                "no row is paged twice: {order:?}"
            );
        }
    }
}

async fn run_all(db: &DatabaseConnection, observer: &DatabaseConnection) {
    migrate(db).await;
    assert_schema_checks(db).await;
    assert_delay_and_next_due(db).await;
    if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        assert_invisible_enqueues_send_once_postgres(db).await;
        assert_enqueue_and_claim_do_not_deadlock(db, observer, &POSTGRES_PROBE).await;
    } else {
        // MySQL's locking reads make the second enqueue wait for the first instead.
        assert_overlapping_enqueues_send_once(db, observer, &MYSQL_PROBE).await;
        assert_enqueue_and_claim_do_not_deadlock(db, observer, &MYSQL_PROBE).await;
    }
    assert_concurrent_dispatchers_deliver_each_row_once(db).await;
    assert_audit_correlation_and_export(db).await;
}

#[tokio::test]
async fn postgres_mail_outbox_and_audit_correlation() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let database = container.create_database("forge_mail_audit").await;
    let db = pool(database.url()).await;
    let observer = sea_orm::Database::connect(database.url())
        .await
        .expect("observer connection");
    run_all(&db, &observer).await;
    observer.close().await.expect("observer should close");
    db.close().await.expect("pool should close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_mail_outbox_and_audit_correlation() {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let container = MysqlTestContainer::start(test_suite()).await;
    let name = format!(
        "forge_mail_audit_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    container.remember_resource(&name);
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .expect("mysql root");
    root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
        .await
        .expect("create database");
    let db = pool(&container.database_url(&name)).await;
    let observer = sea_orm::Database::connect(container.database_url(&name))
        .await
        .expect("observer connection");
    run_all(&db, &observer).await;
    observer.close().await.expect("observer should close");
    db.close().await.expect("pool should close");
    root.execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .await
        .expect("drop database");
    root.close().await.expect("close root");
    container.forget_resource(&name);
}
