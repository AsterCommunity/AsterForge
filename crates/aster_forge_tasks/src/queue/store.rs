//! The `aster_forge_tasks` and `aster_forge_task_lanes` tables and their store (feature `store`,
//! #695).
//!
//! Forge owns the task queue's table: [`TaskStore`] enqueues, claims under a lane's quota, and
//! applies every lifecycle event through one executor ([`TaskStore::apply_in`]): it locks the
//! task's row, reads the clock after the lock (D1), asks [`TaskState::next`](crate::TaskState::next)
//! what the event does, and writes that, by id, under the lock. Nothing else writes a task's
//! status, token or lease. Products reach it through the queue handle, never through the entity.
//!
//! Lock order: a lane row before task rows (a claim), a task row before the product rows its
//! transaction touches.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use aster_forge_db::DbError;
use aster_forge_db::clock::Clock;
use aster_forge_db::lock::StampError;
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimestampProblem;
use sea_orm::DatabaseConnection;

// The queue handle (#695 PR 2) calls the store; until then only the tests do, so outside them
// each module's items are unused (`expect(dead_code)` at the top of each).
pub(crate) mod apply;
pub(crate) mod claim;
pub(crate) mod enqueue;
pub(crate) mod entity;
pub(crate) mod query;
pub(crate) mod row;

/// A value of a task request that [`TaskStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TaskField {
    /// The operator-facing name.
    DisplayName,
    /// The dedupe key.
    DedupeKey,
    /// The ensure's target.
    Target,
    /// The product's scope key.
    Subject,
}

impl std::fmt::Display for TaskField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::DisplayName => "task display name",
            Self::DedupeKey => "task dedupe key",
            Self::Target => "task target",
            Self::Subject => "task subject",
        })
    }
}

/// Why a [`TaskField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value is longer than the column holds.
    TooLong {
        /// The maximum length in characters.
        max_chars: usize,
    },
}

impl std::fmt::Display for TaskFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_chars } => {
                write!(formatter, "must be at most {max_chars} characters")
            }
        }
    }
}

/// Errors returned by [`TaskStore`].
#[derive(Debug, thiserror::Error)]
pub enum TaskStoreError {
    /// A request value was refused before the database was touched. Retrying the same request
    /// fails the same way.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: TaskField,
        /// Why it was refused.
        problem: TaskFieldProblem,
    },
    /// The store's clock read a time no backend stores. Nothing was written.
    #[error("the task store's clock reads an unstorable time")]
    Clock(#[source] TimestampProblem),
    /// **A task row was written**, then setting its times failed ([`StampError`]). The caller's
    /// transaction must roll back, never commit; a row committed anyway keeps its placeholder
    /// times (the Unix epoch), so it is due at once and epoch-dated.
    #[error("a task row was written, then setting its times failed")]
    AfterInsert(#[source] StampError),
    /// A stored task holds a value no Forge version writes in `column` (written outside the
    /// store). The task is set aside: a claim skips it, and nothing changes it.
    #[error("task {id} holds an invalid {column}")]
    CorruptRow {
        /// The task.
        id: i64,
        /// The column.
        column: &'static str,
    },
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the task database operation failed")]
    Database(#[from] DbError),
}

impl TaskStoreError {
    /// Whether the failure is transient and the transaction rolled back: a deadlock or a
    /// serialization failure, which a new transaction may not meet.
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(self, Self::Database(error) if error.is_retryable())
    }
}

type Result<T> = std::result::Result<T, TaskStoreError>;

/// A driver error, classified by `DbError`.
fn database(error: sea_orm::DbErr) -> TaskStoreError {
    TaskStoreError::Database(DbError::from(error))
}

/// The task queue store over `aster_forge_tasks` and `aster_forge_task_lanes`.
///
/// Built once at startup with [`ForgeStore::connect`] (the process's runtime id, recorded in
/// `claimed_by` by every claim, for operators) from the `ForgeReady` that
/// `run_product_migrations` with `aster_forge_tasks::migrations()` (feature `migrations`)
/// extended (or a `SchemaPreflight` requiring this store) returns, and handed to the product's
/// task queue, which clones it (clones share the pool). It never checks the schema again.
///
/// The entity is crate-private and there is no other constructor:
///
/// ```compile_fail,E0599
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_tasks::TaskStore {
///     aster_forge_tasks::TaskStore::new(db)
/// }
/// ```
///
/// Nothing outside Forge applies a lifecycle event by id: the executor is the crate's, and a claim
/// is not even one of its changes (only the lane's claim, under the lane's lock and quota, builds
/// a `Claim`), so no caller can claim a task past its lane:
///
/// ```compile_fail,E0624
/// async fn claim_past_the_lane(store: &aster_forge_tasks::TaskStore) {
///     let _ = store.apply(todo!(), todo!(), todo!()).await;
/// }
/// ```
#[derive(Clone, Debug)]
pub struct TaskStore {
    db: DatabaseConnection,
    /// Read after the row or lane lock each write takes (D1).
    clock: Clock,
    /// This process's runtime instance, written to `claimed_by` by every claim.
    instance: RuntimeId,
    /// The tasks this store (and its clones) found undecodable and set aside: each is logged at
    /// WARN when it is first set aside and at INFO when it decodes again, not on every poll.
    set_aside: Arc<Mutex<BTreeSet<i64>>>,
}

/// Built with `TaskStore::connect(&ready, instance)`: `instance` is the process's runtime id,
/// generated once at startup with `RuntimeId::generate` and shared with the runtime lease.
impl ForgeStore for TaskStore {
    const DOMAIN: ReverseDns = crate::DOMAIN;
    type Config = RuntimeId;

    fn tables() -> Vec<TableSpec> {
        vec![
            TableSpec::of::<entity::task::Entity>(),
            TableSpec::of::<entity::lane::Entity>(),
        ]
    }

    fn assemble(proof: Verified<Self>, instance: RuntimeId) -> Self {
        let (db, clock) = proof.into_parts();
        Self {
            db,
            clock,
            instance,
            set_aside: Arc::default(),
        }
    }
}

impl TaskStore {
    /// The tasks set aside so far.
    fn set_aside_rows(&self) -> MutexGuard<'_, BTreeSet<i64>> {
        self.set_aside
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the task `id` aside because it does not decode (`error`): a claim, a purge or a
    /// listing passes over it. Logged at WARN the first time only.
    fn set_aside(&self, id: i64, error: &TaskStoreError) {
        let first = self.set_aside_rows().insert(id);
        if first {
            aster_forge_logging::warn!(
                task_id = id,
                error = error as &dyn std::error::Error,
                "a task that does not decode is set aside"
            );
        }
    }

    /// The task `id` decodes: if it was set aside, it is no longer (logged at INFO).
    fn readmit(&self, id: i64) {
        let was_set_aside = self.set_aside_rows().remove(&id);
        if was_set_aside {
            aster_forge_logging::info!(task_id = id, "a task set aside decodes again");
        }
    }
}

/// `text` cut to at most `max_chars` characters: for operator text (a name, a progress line, an
/// error code) that is shown, never compared.
fn bounded(text: &str, max_chars: u32) -> String {
    let max_chars = usize::try_from(max_chars).unwrap_or(usize::MAX);
    text.chars().take(max_chars).collect()
}

/// `text` cut to at most `max_bytes` bytes, at a character boundary: for operator text stored in
/// a column bounded in bytes (a failure message in a `MySQL` `text`).
fn bounded_bytes(text: &str, max_bytes: usize) -> String {
    let mut used: usize = 0;
    text.chars()
        .take_while(|character| {
            used = used.saturating_add(character.len_utf8());
            used <= max_bytes
        })
        .collect()
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
