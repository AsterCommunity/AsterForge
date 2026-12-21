//! `db.client.*` instruments recorded through `aster_forge_db`'s metrics hook (feature `db`).
use crate::{MetricResult, MetricsProvider};
use aster_forge_db::{
    DbMetricBackend, DbMetricsRecorder, DbPoolMetric, DbQueryKind, DbQueryMetric, DbQueryOutcome,
};
use std::sync::Arc;

crate::product_metrics! {
    struct DbClientMetricSet {
        operation_duration: histogram_with_buckets("", "db.client.operation.duration", "db.client.operation.duration under astercosm-metrics/v1.", &["db.system.name", "db.operation.name", "error.type"], &[0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0]).with_unit("s"),
        connections: observable_up_down_counter("", "db.client.connection.count", "Native idle/used connection count.", &["db.client.connection.pool.name","db.client.connection.state"]).with_unit("{connection}"),
        connections_max: observable_up_down_counter("", "db.client.connection.max", "Actual finite connection pool limit.", &["db.client.connection.pool.name"]).with_unit("{connection}"),
    }
}

/// Database client metrics for `aster_forge_db`: per-query `db.client.operation.duration` and
/// native pool `db.client.connection.count` / `db.client.connection.max`.
///
/// Build it once per provider and pass it to
/// `(..).opener().metrics(Arc::new(db_metrics))`; clones share the same
/// instruments. Registering it twice on one provider is a duplicate-registration error.
#[derive(Clone)]
pub struct DbClientMetrics {
    provider: MetricsProvider,
    metrics: Arc<DbClientMetricSet>,
}

impl DbClientMetrics {
    /// Registers the `db.client.*` instruments on `provider`.
    ///
    /// # Errors
    /// Returns a registration error, without registering anything, when the provider rejects
    /// the schema (for example because it is already registered).
    pub fn new(provider: &MetricsProvider) -> MetricResult<Self> {
        Ok(Self {
            provider: provider.clone(),
            metrics: Arc::new(DbClientMetricSet::register(provider)?),
        })
    }
}

impl DbMetricsRecorder for DbClientMetrics {
    fn enabled(&self) -> bool {
        self.provider.enabled()
    }

    fn record_db_query(&self, metric: &DbQueryMetric) {
        let backend = match metric.backend {
            DbMetricBackend::Sqlite => "sqlite",
            DbMetricBackend::MySql => "mysql",
            DbMetricBackend::Postgres => "postgresql",
            DbMetricBackend::Other => "other",
        };
        let operation = match metric.kind {
            DbQueryKind::Select => "SELECT",
            DbQueryKind::Insert => "INSERT",
            DbQueryKind::Update => "UPDATE",
            DbQueryKind::Delete => "DELETE",
            DbQueryKind::Pragma => "PRAGMA",
            DbQueryKind::With
            | DbQueryKind::Transaction
            | DbQueryKind::Ddl
            | DbQueryKind::Other => "_OTHER",
        };
        self.metrics
            .operation_duration
            .bind(&[
                backend,
                operation,
                match metric.outcome {
                    DbQueryOutcome::Failed => "other",
                    DbQueryOutcome::Succeeded => "",
                },
            ])
            .observe(metric.elapsed.as_secs_f64());
    }

    fn record_db_pool(&self, pool: &DbPoolMetric<'_>) {
        let metrics = &self.metrics;
        metrics
            .connections
            .bind(&[pool.pool, "idle"])
            .set(f64::from(pool.idle));
        metrics
            .connections
            .bind(&[pool.pool, "used"])
            .set(f64::from(pool.used));
        if let Some(max) = pool.max {
            metrics
                .connections_max
                .bind(&[pool.pool])
                .set(f64::from(max));
        }
    }
}
