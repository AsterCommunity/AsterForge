//! The products' `background_tasks` tables and their import into `aster_forge_tasks` (#695).
//!
//! Both products created the table from one template (the same columns, statuses and wire
//! values), each adding its own ownership columns (`creator_user_id`; `team_id`, `share_id`).
//! [`import_tasks`] copies every task into the Forge table, keeping its id, token, status,
//! attempts, steps, saved state, result and times, so the product's references to task ids, the
//! admin history and running work survive the upgrade. It leaves the legacy table in place: the
//! product's own migration copies its ownership columns into its side table, re-points its
//! foreign keys to `aster_forge_tasks.id`, and drops it.

use aster_forge_db_migration::legacy::{
    LegacyImportError, LegacyImportOutcome, insert_keeping_ids,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::SchemaManager;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, CaseStatement, Expr, ExprTrait as _, Func, InsertStatement, Query, SelectStatement,
};
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, TransactionTrait as _};

use crate::migrations::queue::names;

/// The kind of the scheduled-run history rows both products kept in `background_tasks`. They are
/// not imported: the scheduled task's status row replaces them.
const LEGACY_SCHEDULED_RUN_KIND: &str = "system_runtime";

/// The columns every legacy task table has, as the template created them.
const LEGACY_COLUMNS: &[&str] = &[
    "id",
    "kind",
    "status",
    "display_name",
    "dedupe_key",
    "payload_json",
    "result_json",
    "runtime_json",
    "steps_json",
    "progress_current",
    "progress_total",
    "status_text",
    "attempt_count",
    "next_run_at",
    "processing_token",
    "processing_started_at",
    "last_heartbeat_at",
    "lease_expires_at",
    "started_at",
    "finished_at",
    "last_error",
    "failure_can_retry",
    "created_at",
    "updated_at",
];

/// One ownership column of a product's legacy table, and the prefix that makes its value a
/// subject: `SubjectColumn::new("team_id", "team:")` gives a task of team 7 the subject `team:7`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubjectColumn {
    column: &'static str,
    prefix: &'static str,
}

impl SubjectColumn {
    /// The legacy column `column` (an integer or text), its value written after `prefix`.
    #[must_use]
    pub const fn new(column: &'static str, prefix: &'static str) -> Self {
        Self { column, prefix }
    }
}

/// A product's legacy task table, for [`import_tasks`].
///
/// ```
/// use aster_forge_tasks::legacy::{LegacyTaskTable, SubjectColumn};
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// // A team's task belongs to the team, any other to its creator.
/// const DRIVE_TASKS: LegacyTaskTable = LegacyTaskTable {
///     table: "background_tasks",
///     namespace: ReverseDns::new("com.astercosm.drive"),
///     subject: &[SubjectColumn::new("team_id", "team:"), SubjectColumn::new("creator_user_id", "user:")],
/// };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyTaskTable {
    /// The legacy table (`background_tasks`).
    pub table: &'static str,
    /// The product's namespace, which every imported task gets.
    pub namespace: ReverseDns,
    /// The subject of each task: the first of these columns that is not `NULL`, with its prefix;
    /// none when every one is `NULL` (or the list is empty).
    pub subject: &'static [SubjectColumn],
}

/// Copies the tasks of `table` into `aster_forge_tasks`, keeping their ids, and leaves the legacy
/// table for the product's migration to drop. Call it from a product migration, which runs after
/// the Forge migrations.
///
/// - Every task but the scheduled-run history (kind `system_runtime`) is copied:
///   `runtime_json` becomes `state_json`, a failed task's `failure_can_retry` its retry decision
///   (`manual` when true, `never` otherwise), and a finished task without a finish time finishes
///   at its `updated_at`. Only a held task (`processing`, `canceling`) keeps its lease: it is
///   reclaimed once the lease ends (the hard cutover of `aster_forge_db_migration::legacy`), and
///   one without a lease at once. No task gets an ensure target: the first ensure after the
///   upgrade may queue one redundant task.
/// - Checked first: a legacy task whose id another namespace's task already holds in the Forge
///   table is refused ([`LegacyImportError::Conflicts`] on `id`), before anything is written.
/// - One transaction, server-side (`INSERT ... SELECT`): it inserts the tasks whose id is not in
///   the Forge table under this namespace yet, checks that exactly those were inserted, and rolls
///   back otherwise. On `PostgreSQL` the id sequence moves past the copied ids, never back: a
///   rerun after new tasks were queued (and some deleted) keeps the sequence where it is.
///
/// Idempotent: a rerun finds every task already present and inserts nothing; once the product
/// dropped the legacy table it is [`LegacyImportOutcome::NoLegacyTable`].
///
/// # Errors
///
/// [`LegacyImportError::ForgeTable`] for a legacy table named like a Forge table,
/// [`LegacyImportError::TargetMissing`] when the Forge migrations did not run,
/// [`LegacyImportError::ShapeMismatch`] for a legacy table without the template's columns or the
/// subject columns, [`LegacyImportError::Conflicts`] for ids another namespace holds,
/// [`LegacyImportError::CountMismatch`] and [`LegacyImportError::Incomplete`]
/// when the copy did not verify (rolled back), and [`LegacyImportError::Database`] for a failed
/// statement (a dedupe key already taken in the Forge table among them; nothing is written).
#[expect(
    clippy::disallowed_methods,
    reason = "a migration reports DbErr; the import verifies its rows inside the transaction, and \
              an unknown commit outcome is safe: a rerun finds the copied rows present"
)]
pub async fn import_tasks(
    manager: &SchemaManager<'_>,
    table: &LegacyTaskTable,
) -> Result<LegacyImportOutcome, LegacyImportError> {
    if table
        .table
        .get(..FORGE_PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(FORGE_PREFIX))
    {
        return Err(LegacyImportError::ForgeTable {
            table: table.table.to_owned(),
        });
    }
    if !manager.has_table(table.table).await? {
        return Ok(LegacyImportOutcome::NoLegacyTable);
    }
    if !manager.has_table(names::TABLE).await? {
        return Err(LegacyImportError::TargetMissing {
            target: names::TABLE,
        });
    }
    check_shape(manager, table).await?;
    let db = manager.get_connection();
    let backend = manager.get_database_backend();
    let conflicting = count(db, backend, table, Presence::OtherNamespace).await?;
    if conflicting != 0 {
        return Err(LegacyImportError::Conflicts {
            legacy_table: table.table.to_owned(),
            target: names::TABLE,
            key: vec![names::ID.to_owned()],
            rows: conflicting,
        });
    }
    let transaction = db.begin().await?;
    let total = count(&transaction, backend, table, Presence::Any).await?;
    let already_present = count(&transaction, backend, table, Presence::Imported).await?;
    let expected = total.saturating_sub(already_present);
    let inserted = insert_keeping_ids(&transaction, backend.build(&copy(table, backend)?))
        .await?
        .rows_affected();
    if inserted != expected {
        transaction.rollback().await?;
        return Err(LegacyImportError::CountMismatch {
            legacy_table: table.table.to_owned(),
            expected,
            inserted,
        });
    }
    let missing =
        total.saturating_sub(count(&transaction, backend, table, Presence::Imported).await?);
    if missing != 0 {
        transaction.rollback().await?;
        return Err(LegacyImportError::Incomplete {
            legacy_table: table.table.to_owned(),
            target: names::TABLE,
            missing,
        });
    }
    if backend == DatabaseBackend::Postgres {
        transaction
            .execute_raw(sea_orm_migration::sea_orm::Statement::from_string(
                backend,
                format!(
                    "SELECT setval(pg_get_serial_sequence('{table}', '{id}'), \
                     GREATEST(COALESCE((SELECT MAX(\"{id}\") FROM \"{table}\"), 0) + 1, \
                     nextval(pg_get_serial_sequence('{table}', '{id}'))), false)",
                    table = names::TABLE,
                    id = names::ID,
                ),
            ))
            .await?;
    }
    transaction.commit().await?;
    aster_forge_logging::info!(
        legacy_table = table.table,
        table = names::TABLE,
        inserted,
        already_present,
        "legacy task table imported"
    );
    Ok(LegacyImportOutcome::Imported {
        inserted,
        already_present,
    })
}

/// The prefix of every Forge table's name.
const FORGE_PREFIX: &str = "aster_forge_";

/// Refuses a legacy table that lacks a template or subject column.
async fn check_shape(
    manager: &SchemaManager<'_>,
    table: &LegacyTaskTable,
) -> Result<(), LegacyImportError> {
    let mut missing = Vec::new();
    for column in LEGACY_COLUMNS
        .iter()
        .copied()
        .chain(table.subject.iter().map(|subject| subject.column))
    {
        if !manager.has_column(table.table, column).await? {
            missing.push(column.to_owned());
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(LegacyImportError::ShapeMismatch {
            legacy_table: table.table.to_owned(),
            missing,
            unexpected: Vec::new(),
        })
    }
}

/// Which legacy tasks a statement selects, by what the Forge table holds under their id.
#[derive(Clone, Copy, Debug)]
enum Presence {
    /// Every task the import copies.
    Any,
    /// Those already imported: the Forge table holds their id under this namespace.
    Imported,
    /// Those not imported yet: no Forge task has their id.
    Missing,
    /// Those whose id a task of another namespace holds.
    OtherNamespace,
}

/// The legacy tasks the import copies (every kind but the scheduled-run history), narrowed by
/// `presence`.
fn source_rows(table: &LegacyTaskTable, presence: Presence) -> SelectStatement {
    let mut select = Query::select();
    select
        .from_as(Alias::new(table.table), Alias::new("s"))
        .and_where(source("kind").ne(LEGACY_SCHEDULED_RUN_KIND));
    let namespace = || Expr::col((Alias::new("t"), Alias::new(names::NAMESPACE)));
    match presence {
        Presence::Any => {}
        Presence::Imported => {
            select.and_where(Expr::exists(
                same_id()
                    .and_where(namespace().eq(table.namespace.as_str()))
                    .to_owned(),
            ));
        }
        Presence::Missing => {
            select.and_where(Expr::not_exists(same_id()));
        }
        Presence::OtherNamespace => {
            select.and_where(Expr::exists(
                same_id()
                    .and_where(namespace().ne(table.namespace.as_str()))
                    .to_owned(),
            ));
        }
    }
    select
}

/// The Forge task with the legacy row `s`'s id.
fn same_id() -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new(names::TABLE), Alias::new("t"))
        .and_where(
            Expr::col((Alias::new("t"), Alias::new(names::ID)))
                .equals((Alias::new("s"), Alias::new("id"))),
        )
        .to_owned()
}

/// How many legacy tasks `presence` selects.
#[expect(
    clippy::map_err_ignore,
    reason = "`DbErr::Custom` carries text only, and the conversion's one failure is the negative \
              count the text names"
)]
async fn count(
    db: &impl ConnectionTrait,
    backend: DatabaseBackend,
    table: &LegacyTaskTable,
    presence: Presence,
) -> Result<u64, DbErr> {
    let mut select = source_rows(table, presence);
    select.expr(Func::count(Expr::val(1)));
    let count: i64 = db
        .query_one_raw(backend.build(&select))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("COUNT(*) returned no row".to_owned()))?
        .try_get_by_index(0)?;
    u64::try_from(count).map_err(|_| DbErr::Custom(format!("negative row count {count}")))
}

/// A column of the legacy row `s`.
fn source(column: &'static str) -> Expr {
    Expr::col((Alias::new("s"), Alias::new(column)))
}

/// `s.status` is one of `statuses`.
fn status_in(statuses: &[&'static str]) -> Expr {
    source("status").is_in(statuses.iter().copied())
}

/// The finished statuses.
const FINISHED: &[&str] = &["succeeded", "failed", "canceled"];
/// The statuses whose task a worker holds.
const HELD: &[&str] = &["processing", "canceling"];

/// The `INSERT ... SELECT` of the legacy tasks not in the Forge table yet.
fn copy(table: &LegacyTaskTable, backend: DatabaseBackend) -> Result<InsertStatement, DbErr> {
    let none = || Expr::value(Option::<String>::None);
    let mut select = source_rows(table, Presence::Missing);
    let mut columns = Vec::new();
    let mut take = |column: &'static str, value: Expr| {
        columns.push(Alias::new(column));
        select.expr(value);
    };
    take(names::ID, source("id"));
    take(names::NAMESPACE, Expr::val(table.namespace.as_str()));
    take(names::KIND, source("kind"));
    take(names::STATUS, source("status"));
    take(names::DISPLAY_NAME, source("display_name"));
    take(names::TARGET, none());
    take(names::DEDUPE_KEY, source("dedupe_key"));
    take(names::SUBJECT, subject(table, backend));
    take(names::PAYLOAD_JSON, source("payload_json"));
    take(names::RESULT_JSON, source("result_json"));
    take(names::STATE_JSON, source("runtime_json"));
    take(names::STEPS_JSON, source("steps_json"));
    take(names::PROGRESS_CURRENT, source("progress_current"));
    take(names::PROGRESS_TOTAL, source("progress_total"));
    take(names::STATUS_TEXT, source("status_text"));
    take(names::ATTEMPT_COUNT, source("attempt_count"));
    take(names::NEXT_RUN_AT, source("next_run_at"));
    take(names::PROCESSING_TOKEN, source("processing_token"));
    take(
        names::LEASE_EXPIRES_AT,
        CaseStatement::new()
            .case(status_in(HELD), source("lease_expires_at"))
            .into(),
    );
    take(names::LAST_HEARTBEAT_AT, source("last_heartbeat_at"));
    take(
        names::PROCESSING_STARTED_AT,
        source("processing_started_at"),
    );
    take(names::CLAIMED_BY, none());
    take(names::STARTED_AT, source("started_at"));
    take(
        names::FINISHED_AT,
        CaseStatement::new()
            .case(
                status_in(FINISHED),
                Func::coalesce([source("finished_at"), source("updated_at")]),
            )
            .into(),
    );
    take(names::ERROR_CODE, none());
    take(names::LAST_ERROR, source("last_error"));
    take(
        names::FAILURE_RETRY,
        CaseStatement::new()
            .case(
                source("status")
                    .eq("failed")
                    .and(source("failure_can_retry").eq(true)),
                Expr::val("manual"),
            )
            .case(source("status").eq("failed"), Expr::val("never"))
            .into(),
    );
    take(names::CREATED_AT, source("created_at"));
    take(names::UPDATED_AT, source("updated_at"));
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new(names::TABLE))
        .columns(columns)
        .select_from(select)
        .map_err(|error| DbErr::Custom(format!("the task import statement: {error}")))?;
    Ok(insert)
}

/// The subject of a legacy row: the first non-`NULL` subject column, after its prefix.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: `SQLite` takes the standard `||` with `?`, \
              as a backend sea-orm adds later does"
)]
fn subject(table: &LegacyTaskTable, backend: DatabaseBackend) -> Expr {
    let prefixed = table.subject.iter().map(|subject| {
        // The builder's own placeholders: numbered on `PostgreSQL`, `?` elsewhere.
        let template = match backend {
            DatabaseBackend::MySql => "CONCAT(?, ?)",
            DatabaseBackend::Postgres => "($1 || CAST($2 AS TEXT))",
            _ => "(? || CAST(? AS TEXT))",
        };
        Expr::cust_with_exprs(
            template,
            [Expr::val(subject.prefix), source(subject.column)],
        )
    });
    match table.subject {
        [] => Expr::value(Option::<String>::None),
        [_] => prefixed
            .into_iter()
            .next()
            .unwrap_or_else(|| Expr::value(Option::<String>::None)),
        _ => Func::coalesce(prefixed).into(),
    }
}
