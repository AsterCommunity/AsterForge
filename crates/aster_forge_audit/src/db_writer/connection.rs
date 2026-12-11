//! The writer's own database connection: one, however long the server leaves an attempt
//! unanswered.

use std::panic::resume_unwind;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aster_forge_db::{DbError, DbHandles, DriverStage};
use aster_forge_logging::Instrument as _;
use sea_orm::{DatabaseBackend, DatabaseConnection};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::AuditLogStoreError;

/// How long an attempt may stay unanswered before its connection is closed. A peer that vanished
/// silently never answers, and the driver sets no TCP keepalive. Each close in a row doubles it
/// ([`next_limit`]): a server that is alive but stuck (a `COMMIT` waiting for a dead standby) may
/// keep the closed session, so a day of that leaves about 27, not hundreds.
const UNANSWERED_LIMIT: Duration = Duration::from_mins(5);

/// The longest limit: after a long outage, a peer that vanishes is still noticed within the hour.
const MAX_UNANSWERED_LIMIT: Duration = Duration::from_hours(1);

pub(super) fn next_limit(limit: Duration) -> Duration {
    limit.saturating_mul(2).min(MAX_UNANSWERED_LIMIT)
}

/// How long a close waits for the attempt in flight.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Makes a statement that waits or runs too long fail by itself, well before the buffered writer
/// gives the attempt up after a minute. Runs in each attempt's transaction; on `PostgreSQL` it
/// ends with it, so a shared server connection behind a pooler keeps its own settings. The lock
/// limit is the shorter one, so a lock wait is reported as one.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
const fn statement_limits(backend: DatabaseBackend) -> Option<&'static str> {
    match backend {
        DatabaseBackend::Postgres => Some(
            "SELECT set_config('lock_timeout', '20s', true), \
             set_config('statement_timeout', '30s', true)",
        ),
        DatabaseBackend::MySql => {
            Some("SET SESSION innodb_lock_wait_timeout = 20, SESSION lock_wait_timeout = 20")
        }
        _ => None,
    }
}

/// Runs the writer's attempts, one at a time, on a connection it shares with no one, or on the
/// store's where [`DbHandles::open_dedicated`] has none to offer.
///
/// An attempt on its own connection is a task: when the buffered writer gives it up, it goes on,
/// and the next attempt waits for it instead of opening another connection.
pub(super) struct WriterConnection {
    store: DatabaseConnection,
    handles: DbHandles,
    /// Locked by the attempt that uses it. Empty before the first one and after its pool was
    /// closed.
    own: Arc<AsyncMutex<Option<DatabaseConnection>>>,
    /// The last attempt on the own connection.
    last: Mutex<Option<Attempt>>,
}

/// Closes a pool for new work at once, and waits a moment for what still uses its connection.
async fn close(database: &DatabaseConnection) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a best-effort close of a pool given up on: neither its error nor the timeout leaves anything to do"
    )]
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, database.close_by_ref()).await;
}

/// Whether an attempt got no connection from its pool. The pool may then be stuck for good: it
/// checks a connection that comes back before it lends it again, and a vanished peer never
/// answers that check. So the next attempt opens a new pool.
fn no_connection(error: &AuditLogStoreError) -> bool {
    matches!(
        error,
        AuditLogStoreError::Database(DbError::Driver(error)) if error.stage() == DriverStage::Connect
    )
}

#[derive(Clone)]
struct Attempt {
    database: DatabaseConnection,
    task: AbortHandle,
    /// When it may be closed, and after how long that is.
    deadline: Instant,
    limit: Duration,
    /// Whether that close began. Its connection is not used again, even if an answer came.
    closed: bool,
}

impl Attempt {
    /// Closes the connection, whatever the server does. The pool is closed first: it then closes
    /// the aborted attempt's connection instead of waiting for its answer. Only a `BEGIN` on
    /// `MySQL`, a task of its own, keeps its socket until an answer or TCP ends it; it holds no
    /// rows and writes none.
    async fn close(&self) {
        close(&self.database).await;
        self.task.abort();
    }
}

impl WriterConnection {
    pub(super) fn new(store: DatabaseConnection, handles: DbHandles) -> Self {
        Self {
            store,
            handles,
            own: Arc::default(),
            last: Mutex::new(None),
        }
    }

    fn last(&self) -> MutexGuard<'_, Option<Attempt>> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `work` with the connection and the statement that limits its transactions, once the
    /// attempt before it has ended.
    pub(super) async fn run<T, F>(
        &self,
        work: impl FnOnce(DatabaseConnection, Option<&'static str>) -> F + Send,
    ) -> Result<T, AuditLogStoreError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, AuditLogStoreError>> + Send + 'static,
    {
        let (mut own, limit) = self.after_last().await;
        let database = match own.take() {
            Some(database) => database,
            None => match self.handles.open_dedicated().await? {
                Some(database) => database,
                None => return work(self.store.clone(), None).await,
            },
        };
        let attempt = work(
            database.clone(),
            statement_limits(database.get_database_backend()),
        );
        let used = database.clone();
        let attempt = async move {
            let result = attempt.await;
            if result.as_ref().is_err_and(no_connection) {
                close(&used).await;
            } else {
                *own = Some(used);
            }
            result
        };
        let task = tokio::spawn(attempt.in_current_span().with_current_dispatch());
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "the limit is at most `MAX_UNANSWERED_LIMIT` (one hour), so an instant read now plus it cannot overflow"
        )]
        let deadline = Instant::now() + limit;
        *self.last() = Some(Attempt {
            database,
            task: task.abort_handle(),
            deadline,
            limit,
            closed: false,
        });
        match task.await {
            Ok(result) => result,
            Err(error) => match error.try_into_panic() {
                Ok(panic) => resume_unwind(panic),
                // Aborted by a close, which comes only after the buffered writer gave it up.
                Err(_) => std::future::pending().await,
            },
        }
    }

    /// Waits for the last attempt to end, closing its connection at its deadline. Returns the
    /// next attempt's limit too. Dropped in the middle of a close, the next call completes it.
    async fn after_last(&self) -> (OwnedMutexGuard<Option<DatabaseConnection>>, Duration) {
        let last = self.last().clone();
        let Some(last) = last else {
            return (self.own.clone().lock_owned().await, UNANSWERED_LIMIT);
        };
        if !last.closed {
            let ended = tokio::time::timeout_at(last.deadline, self.own.clone().lock_owned());
            if let Ok(own) = ended.await {
                return (own, UNANSWERED_LIMIT);
            }
            aster_forge_logging::warn!(
                unanswered_ms = u64::try_from(last.limit.as_millis()).unwrap_or(u64::MAX),
                "audit writer closes a connection whose server does not answer"
            );
            if let Some(last) = &mut *self.last() {
                last.closed = true;
            }
        }
        last.close().await;
        let mut own = self.own.clone().lock_owned().await;
        *own = None;
        (own, next_limit(last.limit))
    }

    /// Closes the writer's own connection and ends an attempt still running on it.
    pub(super) async fn close(&self) {
        let last = self.last().clone();
        if let Some(last) = last {
            last.close().await;
        }
    }
}

impl Drop for WriterConnection {
    fn drop(&mut self) {
        if let Some(last) = &*self.last() {
            last.task.abort();
        }
    }
}
