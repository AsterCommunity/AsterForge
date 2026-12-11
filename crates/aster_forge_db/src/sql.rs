//! SQL written as text, recorded in the database query metrics (#191).

use crate::metrics::{
    DbMetricBackend, DbMetricsRecorder, DbQueryKind, DbQueryMetric, DbQueryOutcome,
};
use sea_orm::{ConnectionTrait, DbErr, ExecResult, Statement};
use std::future::Future;
use std::time::Instant;

/// Runs SQL text on a connection or transaction so the database query metrics see it.
///
/// Implemented for every `ConnectionTrait`; bring it into scope with
/// `use aster_forge_db::ExecuteSql`.
///
/// `SeaORM` reports `execute_raw` and its query methods to the metric callback that
/// [`config.opener().metrics(..)`](crate::DatabaseOpen::metrics) installs, but not
/// `ConnectionTrait::execute_unprepared`, and it keeps that callback private. `ExecuteSql` is
/// the one way Forge runs SQL text, on any `ConnectionTrait`: a connection, a transaction
/// (`DatabaseTransaction`, [`TransactionRef`](crate::transaction::TransactionRef)) or a
/// migration's `SchemaManagerConnection`.
///
/// - [`ExecuteSql::execute_sql`] runs one statement through the prepared-statement protocol. The
///   connection's own callback records it, exactly like a query builder's statement. Use it for
///   everything that protocol carries, which is nearly everything.
/// - [`ExecuteSql::execute_unprepared_sql`] runs SQL the prepared-statement protocol refuses: a
///   `PostgreSQL` or `MySQL` script of several statements, and `MySQL` statements outside that
///   protocol (error 1295: `LOCK TABLES`, `UNLOCK TABLES`, `CREATE TRIGGER`, `DROP TRIGGER`,
///   `SHUTDOWN`). The callback cannot be reached from outside `SeaORM`, so the caller passes the
///   recorder the handles were opened with.
///
/// Both return `SeaORM`'s `DbErr` unchanged; recording never alters the result.
///
/// ```no_run
/// use aster_forge_db::ExecuteSql;
///
/// # async fn example(
/// #     db: &sea_orm::DatabaseConnection,
/// #     recorder: &aster_forge_db::SharedDbMetricsRecorder,
/// # ) -> Result<(), sea_orm::DbErr> {
/// db.execute_sql("CREATE INDEX idx_items_name ON items (name)").await?;
/// // Two statements: only the unprepared protocol carries them.
/// db.execute_unprepared_sql(
///     "CREATE TABLE a (id integer); CREATE TABLE b (id integer)",
///     Some(recorder.as_ref()),
/// )
/// .await?;
/// # Ok(())
/// # }
/// ```
pub trait ExecuteSql: ConnectionTrait {
    /// Runs one SQL statement with no bound values through the prepared-statement protocol.
    ///
    /// The connection's metric callback records it with the backend, the kind from its leading
    /// keyword, the outcome and the driver's timing, as it records every query builder's
    /// statement.
    ///
    /// # Errors
    ///
    /// Returns the driver's `DbErr` unchanged. A script of several statements fails on
    /// `PostgreSQL` and `MySQL` (`SQLite` runs them in order), as does a `MySQL` statement outside
    /// the prepared-statement protocol; run those with [`Self::execute_unprepared_sql`].
    fn execute_sql<'a>(
        &'a self,
        sql: &'a str,
    ) -> impl Future<Output = Result<ExecResult, DbErr>> + Send + 'a;

    /// Runs SQL through the unprepared (simple-query) protocol and records one query metric in
    /// `metrics`: the backend, the kind from the leading keyword (of the first statement in a
    /// script), whether it failed and how long the call took, measured with a monotonic clock.
    ///
    /// Use it only for what [`Self::execute_sql`] cannot run. `metrics` is the recorder the
    /// handles were opened with ([`DatabaseOpen::metrics`](crate::DatabaseOpen::metrics)); with
    /// `None`, or a recorder whose [`enabled`](DbMetricsRecorder::enabled) is `false`, nothing is
    /// recorded. The timing includes acquiring the pool connection (or the transaction's lock),
    /// which `SeaORM`'s callback timing leaves out.
    ///
    /// # Errors
    ///
    /// Returns the driver's `DbErr` unchanged, after recording the failure.
    fn execute_unprepared_sql<'a>(
        &'a self,
        sql: &'a str,
        metrics: Option<&'a dyn DbMetricsRecorder>,
    ) -> impl Future<Output = Result<ExecResult, DbErr>> + Send + 'a;
}

impl<C: ConnectionTrait + ?Sized> ExecuteSql for C {
    fn execute_sql<'a>(
        &'a self,
        sql: &'a str,
    ) -> impl Future<Output = Result<ExecResult, DbErr>> + Send + 'a {
        self.execute_raw(Statement::from_string(self.get_database_backend(), sql))
    }

    async fn execute_unprepared_sql(
        &self,
        sql: &str,
        metrics: Option<&dyn DbMetricsRecorder>,
    ) -> Result<ExecResult, DbErr> {
        let metrics = metrics.filter(|metrics| metrics.enabled());
        let started = Instant::now();
        // The only call of `SeaORM`'s method in Forge (#191).
        #[expect(
            clippy::disallowed_methods,
            reason = "the one SQL-text entry point for what the prepared protocol refuses; it records the metric itself"
        )]
        let result = self.execute_unprepared(sql).await;
        if let Some(metrics) = metrics {
            metrics.record_db_query(&DbQueryMetric::new(
                DbMetricBackend::of(self.get_database_backend()),
                DbQueryKind::of_sql(sql),
                if result.is_err() {
                    DbQueryOutcome::Failed
                } else {
                    DbQueryOutcome::Succeeded
                },
                started.elapsed(),
            ));
        }
        result
    }
}
