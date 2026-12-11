//! Database metrics hook.

use std::sync::Arc;
use std::time::Duration;

/// Database backend that executed a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbMetricBackend {
    /// `SQLite` backend.
    Sqlite,
    /// `MySQL` backend.
    MySql,
    /// `PostgreSQL` backend.
    Postgres,
    /// A backend this crate does not classify.
    Other,
}

impl DbMetricBackend {
    pub(crate) const fn of(backend: sea_orm::DbBackend) -> Self {
        match backend {
            sea_orm::DbBackend::Sqlite => Self::Sqlite,
            sea_orm::DbBackend::MySql => Self::MySql,
            sea_orm::DbBackend::Postgres => Self::Postgres,
            _ => Self::Other,
        }
    }
}

/// Low-cardinality kind of a query, taken from its leading SQL keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbQueryKind {
    /// SELECT query.
    Select,
    /// INSERT query.
    Insert,
    /// UPDATE query.
    Update,
    /// DELETE query.
    Delete,
    /// Common table expression query.
    With,
    /// Transaction control statement.
    Transaction,
    /// Data definition statement.
    Ddl,
    /// `SQLite` PRAGMA statement.
    Pragma,
    /// Query kind that could not be classified cheaply.
    Other,
}

impl DbQueryKind {
    /// The kind of `sql` from its leading keyword, case-insensitively; a script of several
    /// statements is the kind of its first.
    pub(crate) fn of_sql(sql: &str) -> Self {
        match sql
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase()
            .as_str()
        {
            "SELECT" => Self::Select,
            "INSERT" => Self::Insert,
            "UPDATE" => Self::Update,
            "DELETE" => Self::Delete,
            "WITH" => Self::With,
            "BEGIN" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => Self::Transaction,
            "CREATE" | "ALTER" | "DROP" | "TRUNCATE" => Self::Ddl,
            "PRAGMA" => Self::Pragma,
            _ => Self::Other,
        }
    }
}

/// Whether a query the driver ran succeeded ([`DbQueryMetric::outcome`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbQueryOutcome {
    /// The statement returned without an error.
    Succeeded,
    /// The statement failed.
    Failed,
}

/// One executed query, without its SQL text or parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbQueryMetric {
    /// Database backend that executed the query.
    pub backend: DbMetricBackend,
    /// Low-cardinality query kind.
    pub kind: DbQueryKind,
    /// Whether the query succeeded.
    pub outcome: DbQueryOutcome,
    /// Query duration observed by the database driver.
    pub elapsed: Duration,
}

impl DbQueryMetric {
    /// Creates a database query metric.
    #[must_use]
    pub const fn new(
        backend: DbMetricBackend,
        kind: DbQueryKind,
        outcome: DbQueryOutcome,
        elapsed: Duration,
    ) -> Self {
        Self {
            backend,
            kind,
            outcome,
            elapsed,
        }
    }

    /// The metric of one statement `SeaORM` reported to the connection's metric callback.
    pub(crate) fn from_sea_orm(info: &sea_orm::metric::Info<'_>) -> Self {
        Self::new(
            DbMetricBackend::of(info.statement.db_backend),
            DbQueryKind::of_sql(&info.statement.sql),
            if info.failed {
                DbQueryOutcome::Failed
            } else {
                DbQueryOutcome::Succeeded
            },
            info.elapsed,
        )
    }
}

/// Native connection-pool state read without acquiring a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbPoolMetric<'a> {
    /// Static pool name, for example `main.writer`.
    pub pool: &'a str,
    /// Idle connections.
    pub idle: u32,
    /// Connections in use.
    pub used: u32,
    /// Configured pool maximum, when the driver reports a finite one.
    pub max: Option<u32>,
}

/// Receives database metrics from the connection helpers.
///
/// Handles opened with [`config.opener().metrics(recorder)`](crate::DatabaseOpen::metrics)
/// report every query, and native pool snapshots on request, to a `DbMetricsRecorder`. The
/// recorder decides labels and instruments: `aster_forge_metrics::DbClientMetrics` (feature
/// `db`) records the shared `db.client.*` instruments, and a product can implement the trait
/// itself. This crate never depends on a metrics backend.
///
/// The callback sees every statement `SeaORM` prepares. SQL written as text runs through
/// [`ExecuteSql`](crate::ExecuteSql), which keeps it on that path, or records it on the recorder
/// itself when it must run unprepared.
pub trait DbMetricsRecorder: Send + Sync {
    /// Returns whether queries are recorded. When `false` at open time, the connection installs
    /// no per-query callback at all.
    fn enabled(&self) -> bool;

    /// Records one executed query.
    fn record_db_query(&self, metric: &DbQueryMetric);

    /// Records one pool snapshot from [`DbHandles::record_pool_metrics`](crate::DbHandles::record_pool_metrics).
    fn record_db_pool(&self, _pool: &DbPoolMetric<'_>) {}
}

/// Shared trait object for database metrics recorders.
pub type SharedDbMetricsRecorder = Arc<dyn DbMetricsRecorder>;

#[cfg(test)]
mod tests {
    use super::DbQueryKind;

    #[test]
    fn the_kind_is_the_leading_keyword_in_any_case() {
        for (sql, kind) in [
            (" SELECT 1", DbQueryKind::Select),
            ("insert into users values (1)", DbQueryKind::Insert),
            ("UPDATE users SET name = ?", DbQueryKind::Update),
            ("delete from users", DbQueryKind::Delete),
            (
                "WITH recent AS (SELECT 1) SELECT * FROM recent",
                DbQueryKind::With,
            ),
            ("BEGIN", DbQueryKind::Transaction),
            ("CREATE TABLE example (id integer)", DbQueryKind::Ddl),
            ("PRAGMA foreign_keys=ON", DbQueryKind::Pragma),
            ("\n\tdrop table a; select 1", DbQueryKind::Ddl),
            ("VACUUM", DbQueryKind::Other),
            ("", DbQueryKind::Other),
        ] {
            assert_eq!(DbQueryKind::of_sql(sql), kind, "{sql:?}");
        }
    }
}
