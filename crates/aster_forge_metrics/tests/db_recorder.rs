//! The `db` feature: `DbClientMetrics` implements `aster_forge_db`'s recorder trait and records
//! the `db.client.*` instruments on its own provider registration.
#![cfg_attr(
    all(feature = "db", feature = "backend-prometheus"),
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
#![cfg(feature = "db")]
use aster_forge_db::DbMetricsRecorder;
#[cfg(feature = "backend-prometheus")]
use aster_forge_db::{DbMetricBackend, DbPoolMetric, DbQueryKind, DbQueryMetric, DbQueryOutcome};
use aster_forge_metrics::*;
#[cfg(feature = "backend-prometheus")]
use std::time::Duration;

#[test]
fn a_provider_without_readers_gives_a_disabled_recorder() {
    let provider = MetricsProvider::builder().build().unwrap();
    let db = DbClientMetrics::new(&provider).unwrap();
    assert!(!db.enabled());
    // Clones share the registration instead of registering again.
    assert!(!db.clone().enabled());
}

#[cfg(feature = "backend-prometheus")]
#[test]
fn it_registers_once_per_provider_next_to_the_infrastructure_recorder() {
    let provider = MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let infrastructure = InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
    let db = DbClientMetrics::new(&provider).unwrap();
    assert!(db.enabled());
    assert!(infrastructure.enabled());
    assert!(matches!(
        DbClientMetrics::new(&provider),
        Err(MetricError::DuplicateRegistration)
    ));
    let names: Vec<_> = provider.descriptors().iter().map(|d| d.name).collect();
    for name in [
        "db.client.operation.duration",
        "db.client.connection.count",
        "db.client.connection.max",
    ] {
        assert_eq!(names.iter().filter(|n| **n == name).count(), 1, "{name}");
    }
}

#[cfg(feature = "backend-prometheus")]
fn setup() -> (MetricsProvider, DbClientMetrics) {
    let provider = MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap();
    let db = DbClientMetrics::new(&provider).unwrap();
    (provider, db)
}

#[cfg(feature = "backend-prometheus")]
fn assert_sample(raw: &str, name: &str, labels: &[&str], expected: f64) {
    let lines: Vec<_> = raw
        .lines()
        .filter(|line| {
            line.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('{'))
                && labels.iter().all(|label| line.contains(label))
        })
        .collect();
    assert_eq!(lines.len(), 1, "{name} {labels:?}: {raw}");
    let actual: f64 = lines[0].rsplit_once(' ').unwrap().1.parse().unwrap();
    assert!(
        (actual - expected).abs() < f64::EPSILON,
        "{name} {labels:?}: expected {expected}, got {actual}"
    );
}

#[cfg(feature = "backend-prometheus")]
#[tokio::test]
async fn queries_and_pools_are_recorded_under_the_v1_names_and_labels() {
    let (provider, db) = setup();
    assert!(db.enabled());
    db.record_db_query(&DbQueryMetric::new(
        DbMetricBackend::Postgres,
        DbQueryKind::Select,
        DbQueryOutcome::Succeeded,
        Duration::from_millis(250),
    ));
    db.record_db_query(&DbQueryMetric::new(
        DbMetricBackend::MySql,
        DbQueryKind::Ddl,
        DbQueryOutcome::Failed,
        Duration::from_millis(5),
    ));
    db.record_db_pool(&DbPoolMetric {
        pool: "main.writer",
        idle: 3,
        used: 2,
        max: Some(5),
    });
    // A pool without a finite maximum publishes no max series.
    db.record_db_pool(&DbPoolMetric {
        pool: "main.reader",
        idle: 0,
        used: 0,
        max: None,
    });
    let raw = provider
        .export_prometheus(Duration::from_secs(1))
        .await
        .unwrap();

    let ok = [
        "db_system_name=\"postgresql\"",
        "db_operation_name=\"SELECT\"",
    ];
    assert_sample(&raw, "db_client_operation_duration_seconds_count", &ok, 1.0);
    assert_sample(&raw, "db_client_operation_duration_seconds_sum", &ok, 0.25);
    let failed = [
        "db_system_name=\"mysql\"",
        "db_operation_name=\"_OTHER\"",
        "error_type=\"other\"",
    ];
    assert_sample(
        &raw,
        "db_client_operation_duration_seconds_count",
        &failed,
        1.0,
    );
    assert!(!raw.lines().any(|line| {
        line.contains("db_system_name=\"postgresql\"") && line.contains("error_type=")
    }));
    for (state, value) in [("idle", 3.0), ("used", 2.0)] {
        let labels = [
            "db_client_connection_pool_name=\"main.writer\"",
            &format!("db_client_connection_state=\"{state}\""),
        ];
        assert_sample(&raw, "db_client_connection_count", &labels, value);
    }
    assert_sample(
        &raw,
        "db_client_connection_max",
        &["db_client_connection_pool_name=\"main.writer\""],
        5.0,
    );
    assert!(!raw.lines().any(|line| {
        line.starts_with("db_client_connection_max{") && line.contains("main.reader")
    }));
    provider.shutdown(Duration::from_secs(1)).await.unwrap();
}
