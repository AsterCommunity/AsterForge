//! Database metrics hook.
//!
//! Handles opened with [`Database::connect(..).metrics(recorder)`](crate::DatabaseOpen::metrics)
//! report every query, and native pool snapshots on request, to a [`DbMetricsRecorder`]. The
//! recorder decides labels and instruments: `aster_forge_metrics::DbClientMetrics` (feature
//! `db`) records the shared `db.client.*` instruments, and a product can implement the trait
//! itself. This crate never depends on a metrics backend.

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

/// One executed query, without its SQL text or parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbQueryMetric {
    /// Database backend that executed the query.
    pub backend: DbMetricBackend,
    /// Low-cardinality query kind.
    pub kind: DbQueryKind,
    /// Whether the query failed.
    pub failed: bool,
    /// Query duration observed by the database driver.
    pub elapsed: Duration,
}

impl DbQueryMetric {
    /// Creates a database query metric.
    #[must_use]
    pub const fn new(
        backend: DbMetricBackend,
        kind: DbQueryKind,
        failed: bool,
        elapsed: Duration,
    ) -> Self {
        Self {
            backend,
            kind,
            failed,
            elapsed,
        }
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
