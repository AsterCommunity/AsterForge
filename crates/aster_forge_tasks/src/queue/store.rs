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

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use aster_forge_db::DbError;
use aster_forge_db::clock::Clock;
use aster_forge_db::lock::StampError;
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::text::FreeText;
use aster_forge_utils::time::TimestampProblem;
use sea_orm::DatabaseConnection;

use entity::task::TASK_JSON_MAX_BYTES;

// The queue handle (#695 PR 2) calls the store; until then only the tests do, so outside them
// each module's items are unused (`expect(dead_code)` at the top of each).
pub(crate) mod apply;
pub(crate) mod claim;
pub(crate) mod enqueue;
pub(crate) mod entity;
pub(crate) mod query;
pub(crate) mod row;
mod walk;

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
    /// The kind's payload.
    Payload,
    /// The kind's output.
    Output,
    /// The handler's saved state.
    State,
    /// The steps.
    Steps,
}

impl std::fmt::Display for TaskField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::DisplayName => "task display name",
            Self::DedupeKey => "task dedupe key",
            Self::Target => "task target",
            Self::Subject => "task subject",
            Self::Payload => "task payload",
            Self::Output => "task output",
            Self::State => "task saved state",
            Self::Steps => "task steps",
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
    /// The JSON is larger than a task stores (`aster_forge_tasks` stores at most 4 MiB per
    /// payload, output, saved state or steps).
    TooLarge {
        /// The maximum size in bytes.
        max_bytes: usize,
    },
}

impl std::fmt::Display for TaskFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_chars } => {
                write!(formatter, "must be at most {max_chars} characters")
            }
            Self::TooLarge { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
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
    /// A stored task holds a value no Forge version writes (written outside the store): in
    /// `column`, or one the driver cannot read into its column's type (`None`: an `int` past
    /// `i32::MAX` in `SQLite`, a time it cannot parse, `PostgreSQL`'s `infinity`). Claims and
    /// purges pass over it; a listing reports it beside the other tasks.
    #[error("task {id} holds a value no Forge version writes")]
    CorruptRow {
        /// The task.
        id: i64,
        /// The column, when the lifecycle refused its value.
        column: Option<&'static str>,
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

/// A driver error reading the task `id`: [`TaskStoreError::CorruptRow`] when the driver could not
/// read a value of the row ([`aster_forge_db::is_row_decode_failure`]), the classified
/// [`TaskStoreError::Database`] otherwise.
fn reading(id: i64) -> impl FnOnce(sea_orm::DbErr) -> TaskStoreError {
    move |error| {
        if aster_forge_db::is_row_decode_failure(&error) {
            row::UndecodableTask::unreadable(id).into()
        } else {
            database(error)
        }
    }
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
/// The executor isn't reachable outside the crate. (That no caller claims a task past its lane
/// is a property of the executor's change type, which has no `Claim` or `Purge`: only the lane's
/// claim builds a `Claim`, under the lane's lock and quota, and only retention a `Purge`.)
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
    /// How many tasks of each namespace the last purge of it found undecodable: a namespace's
    /// count is logged at WARN when it changes to a positive one and at INFO when it drops to
    /// zero, never on every run, and never because another namespace's differs (shared by
    /// clones).
    undecodable: Arc<Mutex<HashMap<ReverseDns, u64>>>,
}

/// Built with `TaskStore::connect(&ready, instance)`: `instance` is the process's runtime id,
/// generated once at startup with `RuntimeId::generate` and shared with the runtime lease. On
/// `MySQL` it needs a `max_allowed_packet` of at least 16 MiB: one write carries up to three JSON
/// values of 4 MiB each (the server's default is 64 MiB).
impl ForgeStore for TaskStore {
    const DOMAIN: ReverseDns = crate::DOMAIN;
    type Config = RuntimeId;
    const MIN_ALLOWED_PACKET: u64 = 16 * 1024 * 1024;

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
            undecodable: Arc::default(),
        }
    }
}

impl TaskStore {
    /// Records how many tasks of `namespace` do not decode, from a purge's count, and logs a
    /// change of that namespace's count: WARN when tasks are undecodable (a new count), INFO when
    /// none is any more. Returns whether it logged. Claims and purges pass them over; a repaired
    /// row is selected again at once.
    fn record_undecodable(&self, namespace: &ReverseDns, count: u64) -> bool {
        let before = self
            .undecodable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(namespace.clone(), count)
            .unwrap_or(0);
        if count == before {
            return false;
        }
        if count > 0 {
            aster_forge_logging::warn!(
                namespace = %namespace,
                tasks = count,
                "tasks that do not decode are left out of claims and retention; repair or delete them"
            );
        } else {
            aster_forge_logging::info!(namespace = %namespace, "every task decodes again");
        }
        true
    }
}

/// Operator text for a column of `width` characters ([`FreeText::chars`]: NUL replaced, cut at a
/// character).
fn operator_text(text: &str, width: u32) -> String {
    FreeText::chars(text, usize::try_from(width).unwrap_or(usize::MAX)).into_string()
}

/// Refuses a JSON value larger than a task stores ([`TASK_JSON_MAX_BYTES`]).
fn check_json(field: TaskField, json: Option<&str>) -> Result<()> {
    match json {
        Some(json) if json.len() > TASK_JSON_MAX_BYTES => Err(TaskStoreError::InvalidEntry {
            field,
            problem: TaskFieldProblem::TooLarge {
                max_bytes: TASK_JSON_MAX_BYTES,
            },
        }),
        Some(_) | None => Ok(()),
    }
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
