//! Concurrent adoption: hold the migration lock while observing the second starter.

use super::*;
use aster_forge_db_migration::MigrationLockOptions;

/// A pause inside the migration lock, for [`concurrent_starts`]: the starter that applies
/// [`GateMigration`] stops there, holding the lock, until the test releases it.
struct Gate {
    entered: std::sync::atomic::AtomicUsize,
    inside: tokio::sync::Notify,
    /// Set once; releases every starter waiting in the gate, however many entered it.
    release: tokio::sync::watch::Sender<bool>,
}

impl Gate {
    fn new() -> Self {
        Self {
            entered: std::sync::atomic::AtomicUsize::new(0),
            inside: tokio::sync::Notify::new(),
            release: tokio::sync::watch::Sender::new(false),
        }
    }
}

static GATE: std::sync::Mutex<Option<std::sync::Arc<Gate>>> = std::sync::Mutex::new(None);
/// The backends' adoption tests run in parallel; one gate is armed at a time.
static GATE_USER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct GateMigration;

impl MigrationName for GateMigration {
    fn name(&self) -> &'static str {
        "m20261202_000099_gate"
    }
}

#[async_trait]
impl MigrationTrait for GateMigration {
    async fn up(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        let gate = GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            gate.entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            gate.inside.notify_one();
            let mut released = gate.release.subscribe();
            released
                .wait_for(|released| *released)
                .await
                .map_err(|error| DbErr::Custom(format!("gate dropped: {error}")))?;
        }
        Ok(())
    }
}

/// [`Adopted`] plus [`GateMigration`] last.
struct Gated;

impl MigratorTrait for Gated {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations = Adopted::migrations();
        migrations.push(Box::new(GateMigration));
        migrations
    }
}

/// Waits until a second session is observed waiting for the migration lock that the first
/// starter holds: on `PostgreSQL` a session that ran `pg_try_advisory_lock` after `since` (a
/// server timestamp) without holding an advisory lock; on `MySQL` a pending `GET_LOCK` on the
/// namespace. `SQLite` has no observable lock wait (a second starter waits in its
/// `BEGIN IMMEDIATE`); [`concurrent_starts`] proves that wait with a short-timeout starter
/// instead, so nothing is checked here.
async fn wait_until_contending(
    db: &DatabaseConnection,
    lock: &MigrationLockOptions,
    since: &str,
    second: &tokio::task::JoinHandle<
        Result<aster_forge_db::schema::ForgeReady, ForgeMigrationsError>,
    >,
) {
    let backend = db.get_database_backend();
    let probe = match backend {
        DatabaseBackend::Postgres => Statement::from_sql_and_values(
            backend,
            "SELECT CAST(COUNT(*) AS BIGINT) FROM pg_stat_activity a \
             WHERE a.datname = current_database() AND a.pid <> pg_backend_pid() \
             AND a.query LIKE 'SELECT pg_try_advisory_lock%' \
             AND a.state_change > CAST($1 AS timestamptz) \
             AND NOT EXISTS (SELECT 1 FROM pg_locks l \
             WHERE l.pid = a.pid AND l.locktype = 'advisory' AND l.granted)",
            [since.into()],
        ),
        DatabaseBackend::MySql => Statement::from_sql_and_values(
            backend,
            "SELECT CAST(COUNT(*) AS SIGNED) FROM performance_schema.metadata_locks \
             WHERE object_type = 'USER LEVEL LOCK' AND object_name = ? \
             AND lock_status = 'PENDING'",
            [lock.namespace().into()],
        ),
        _ => return,
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(1);
    loop {
        let waiting: i64 = db
            .query_one_raw(probe.clone())
            .await
            .expect("lock probe")
            .and_then(|row| row.try_get_by_index::<i64>(0).ok())
            .unwrap_or(0);
        if waiting > 0 {
            return;
        }
        assert!(
            !second.is_finished(),
            "the second starter finished without waiting for the lock"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second starter never waited for the migration lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Two instances start on an upgraded database while one of them holds the migration lock:
/// the first stops inside the lock (in [`GateMigration`]), the second starts and is observed
/// waiting for the lock (on `SQLite`, a short-timeout starter times out at `BEGIN IMMEDIATE`
/// first), then the first is released. Both succeed, the gate runs once (the
/// second starter found it applied), and every row is imported exactly once.
pub(super) async fn concurrent_starts(
    first: &DatabaseConnection,
    second: &DatabaseConnection,
    impatient: &DatabaseConnection,
) {
    reset(first).await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(first, None)
        .await
        .expect("pre-adoption schema");
    seed_legacy(first).await;
    let before = legacy_snapshot(first).await;
    let lock = lock();
    let _gate_user = GATE_USER.lock().await;
    let gate = std::sync::Arc::new(Gate::new());
    *GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate.clone());
    let start = |db: &DatabaseConnection| {
        let db = db.clone();
        let lock = lock.clone();
        tokio::spawn(async move {
            run_product_migrations::<Gated>(
                &db,
                config_set(),
                &lock,
                aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                    aster_forge_utils::time::SystemClock,
                )),
            )
            .await
        })
    };
    let bound = std::time::Duration::from_mins(2);
    let one = start(first);
    tokio::time::timeout(bound, gate.inside.notified())
        .await
        .expect("the first starter reached the gate inside the lock");
    let since: String = if first.get_database_backend() == DatabaseBackend::Postgres {
        first
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT CAST(clock_timestamp() AS TEXT)",
            ))
            .await
            .expect("server time")
            .and_then(|row| row.try_get_by_index::<String>(0).ok())
            .expect("server time")
    } else {
        String::new()
    };
    if first.get_database_backend() == DatabaseBackend::Sqlite {
        // SQLite serializes writers at `BEGIN IMMEDIATE`: a starter whose busy timeout is short
        // gives up at that `BEGIN` with a retryable lock timeout while the first holds the
        // lock, before anything of its own runs (the gate count stays at one).
        let error = run_product_migrations::<Gated>(
            impatient,
            config_set(),
            &lock,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect_err("the first starter holds the SQLite writer lock");
        assert!(
            matches!(
                error,
                ForgeMigrationsError::Lock(aster_forge_db_migration::MigrationLockError::Timeout)
            ),
            "expected the lock to time out, got {error:?}"
        );
        assert_eq!(gate.entered.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    let two = start(second);
    wait_until_contending(first, &lock, &since, &two).await;
    assert_eq!(gate.entered.load(std::sync::atomic::Ordering::SeqCst), 1);
    gate.release.send_replace(true);
    tokio::time::timeout(bound, one)
        .await
        .expect("the first starter finished")
        .expect("first task")
        .expect("first starter");
    tokio::time::timeout(bound, two)
        .await
        .expect("the second starter finished")
        .expect("second task")
        .expect("second starter");
    *GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    assert_eq!(
        gate.entered.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the second starter ran after the first committed"
    );
    assert_eq!(forge_snapshot(first).await, before);
    assert_eq!(
        history(first, FORGE_MIGRATION_TABLE).await,
        forge_entry_names()
    );
    assert_eq!(history(first, "seaql_migrations").await, names::<Gated>());
}
