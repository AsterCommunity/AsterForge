use super::{
    HealthCheckOptions, HealthCheckRegistry, HealthCheckRegistryBuilder, HealthCheckRequirement,
    HealthCheckScope, HealthCheckScopes, HealthComponentDetail, HealthComponentDetailValue,
    HealthComponentReport, HealthMetricsRecorder, HealthStatus, SystemHealthReport,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn health_status_reports_wire_values_and_issues() {
    assert_eq!(HealthStatus::Healthy.as_str(), "healthy");
    assert_eq!(HealthStatus::Degraded.as_str(), "degraded");
    assert_eq!(HealthStatus::Unhealthy.as_str(), "unhealthy");
    assert!(!HealthStatus::Healthy.is_issue());
    assert!(HealthStatus::Degraded.is_issue());
    assert!(HealthStatus::Unhealthy.is_issue());
}

#[test]
fn component_constructors_preserve_name_status_and_message() {
    assert_eq!(
        HealthComponentReport::healthy("database", "ok"),
        HealthComponentReport {
            name: "database",
            status: HealthStatus::Healthy,
            message: "ok".to_string(),
            duration: None,
            details: Vec::new(),
        }
    );
    assert_eq!(
        HealthComponentReport::degraded("cache", "fallback").status,
        HealthStatus::Degraded
    );
    assert_eq!(
        HealthComponentReport::unhealthy("database", "down").status,
        HealthStatus::Unhealthy
    );
    assert_eq!(
        HealthComponentReport::healthy("cache", "ok")
            .with_duration(Duration::from_millis(3))
            .with_detail("backend", "memory"),
        HealthComponentReport {
            name: "cache",
            status: HealthStatus::Healthy,
            message: "ok".to_string(),
            duration: Some(Duration::from_millis(3)),
            details: vec![HealthComponentDetail {
                key: "backend".to_string(),
                value: HealthComponentDetailValue::Text("memory".to_string()),
            }],
        }
    );
    let report = HealthComponentReport::healthy("cache", "ok")
        .with_detail("backend", "memory")
        .with_detail("queue_depth", 7_u64)
        .with_detail("healthy", true)
        .with_detail("latency", Duration::from_millis(42));
    assert_eq!(
        report
            .detail("backend")
            .and_then(HealthComponentDetailValue::as_text),
        Some("memory")
    );
    assert_eq!(
        report
            .detail("queue_depth")
            .and_then(HealthComponentDetailValue::as_unsigned),
        Some(7)
    );
    assert_eq!(
        report
            .detail("healthy")
            .and_then(HealthComponentDetailValue::as_boolean),
        Some(true)
    );
    assert_eq!(
        report
            .detail("latency")
            .and_then(HealthComponentDetailValue::as_duration_millis),
        Some(42)
    );
    assert_eq!(report.detail("missing"), None);
}

#[test]
fn component_details_serialize_as_typed_schema() {
    let details = vec![
        HealthComponentDetail::new("backend", "redis"),
        HealthComponentDetail::new("queue_depth", 12_u64),
        HealthComponentDetail::new("healthy", true),
        HealthComponentDetail::new("latency", Duration::from_millis(42)),
    ];

    let encoded = serde_json::to_value(&details).unwrap();

    assert_eq!(
        encoded,
        serde_json::json!([
            { "key": "backend", "value": { "type": "text", "value": "redis" } },
            { "key": "queue_depth", "value": { "type": "unsigned", "value": 12 } },
            { "key": "healthy", "value": { "type": "boolean", "value": true } },
            { "key": "latency", "value": { "type": "duration_millis", "value": 42 } }
        ])
    );
}

#[test]
fn health_check_scopes_select_expected_views() {
    assert_eq!(HealthCheckScope::Readiness.as_str(), "readiness");
    assert!(HealthCheckScopes::all().contains(HealthCheckScope::Liveness));
    assert!(HealthCheckScopes::all().contains(HealthCheckScope::Readiness));
    assert!(HealthCheckScopes::all().contains(HealthCheckScope::Diagnostics));
    assert!(HealthCheckScopes::readiness_and_diagnostics().contains(HealthCheckScope::Readiness));
    assert!(HealthCheckScopes::readiness_and_diagnostics().contains(HealthCheckScope::Diagnostics));
    assert!(!HealthCheckScopes::readiness_and_diagnostics().contains(HealthCheckScope::Liveness));
}

#[test]
fn system_health_report_status_and_summary_follow_worst_component() {
    let healthy = SystemHealthReport::new(vec![
        HealthComponentReport::healthy("database", "ok"),
        HealthComponentReport::healthy("cache", "ok"),
    ]);
    assert!(!healthy.has_issues());
    assert_eq!(healthy.status(), HealthStatus::Healthy);
    assert_eq!(healthy.summary(), "database healthy, cache healthy");

    let degraded = SystemHealthReport::new(vec![
        HealthComponentReport::healthy("database", "ok"),
        HealthComponentReport::degraded("cache", "fallback"),
    ]);
    assert!(degraded.has_issues());
    assert_eq!(degraded.status(), HealthStatus::Degraded);
    assert_eq!(degraded.summary(), "database healthy, cache degraded");
    assert_eq!(
        degraded.details(),
        "database=healthy: ok; cache=degraded: fallback"
    );
    assert_eq!(degraded.issue_summary(), "cache degraded");
    assert_eq!(degraded.issue_details(), "cache=degraded: fallback");

    let unhealthy = SystemHealthReport::new(vec![
        HealthComponentReport::degraded("cache", "fallback"),
        HealthComponentReport::unhealthy("database", "down"),
    ]);
    assert!(unhealthy.has_issues());
    assert_eq!(unhealthy.status(), HealthStatus::Unhealthy);
    assert_eq!(unhealthy.summary(), "cache degraded, database unhealthy");
    assert_eq!(
        unhealthy.issue_summary(),
        "cache degraded, database unhealthy"
    );
    assert_eq!(
        unhealthy.issue_details(),
        "cache=degraded: fallback; database=unhealthy: down"
    );
}

#[test]
fn empty_system_health_report_has_explicit_summary() {
    let report = SystemHealthReport::new(Vec::new());

    assert!(!report.has_issues());
    assert_eq!(report.status(), HealthStatus::Healthy);
    assert_eq!(
        report.summary(),
        "system health check did not run any components"
    );
    assert_eq!(report.details(), "");
    assert_eq!(
        report.issue_summary(),
        "system health check did not run any components"
    );
    assert_eq!(report.issue_details(), "");
}

#[tokio::test]
async fn health_check_registry_applies_configure_function() {
    let registry = HealthCheckRegistry::configured(|registry| {
        registry
            .register_with_options(
                "database",
                HealthCheckOptions::required(None)
                    .with_scopes(HealthCheckScopes::readiness_and_diagnostics()),
                || async { HealthComponentReport::healthy("database", "ok") },
            )
            .configure(|registry| {
                registry.register_with_options(
                    "cache",
                    HealthCheckOptions::optional(None)
                        .with_scopes(HealthCheckScopes::diagnostics()),
                    || async { HealthComponentReport::healthy("cache", "ok") },
                );
            });
    });

    let readiness = registry.run_scope(HealthCheckScope::Readiness).await;
    let diagnostics = registry.run_scope(HealthCheckScope::Diagnostics).await;

    assert_eq!(readiness.components.len(), 1);
    assert_eq!(readiness.components[0].name, "database");
    assert_eq!(diagnostics.components.len(), 2);
    assert_eq!(
        registry
            .descriptors_for_scope(HealthCheckScope::Readiness)
            .len(),
        1
    );
}

#[tokio::test]
async fn health_check_registry_runs_registered_checks_concurrently_in_registration_order() {
    let mut registry = HealthCheckRegistry::new();
    registry
        .register_required("database", None, || async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            HealthComponentReport::healthy("database", "ok")
        })
        .register_optional("cache", None, || async {
            HealthComponentReport::degraded("cache", "fallback")
        });

    let started = std::time::Instant::now();
    let report = registry.run().await;

    assert_eq!(registry.len(), 2);
    assert_eq!(report.status(), HealthStatus::Degraded);
    assert_eq!(report.summary(), "database healthy, cache degraded");
    assert!(started.elapsed() < Duration::from_millis(80));
    assert_eq!(report.components[0].name, "database");
    assert_eq!(report.components[1].name, "cache");
    assert!(report.duration.is_some());
    assert!(
        report
            .components
            .iter()
            .all(|component| component.duration.is_some())
    );
}

#[tokio::test]
async fn health_check_registry_runs_selected_scope_only() {
    let mut registry = HealthCheckRegistry::new();
    registry
        .register_with_options(
            "database",
            HealthCheckOptions::required(None)
                .with_scopes(HealthCheckScopes::readiness_and_diagnostics()),
            || async { HealthComponentReport::healthy("database", "ok") },
        )
        .register_with_options(
            "cache",
            HealthCheckOptions::optional(None).with_scopes(HealthCheckScopes::diagnostics()),
            || async { HealthComponentReport::healthy("cache", "ok") },
        );

    let readiness = registry.run_scope(HealthCheckScope::Readiness).await;
    let diagnostics = registry.run_scope(HealthCheckScope::Diagnostics).await;

    assert_eq!(readiness.components.len(), 1);
    assert_eq!(readiness.components[0].name, "database");
    assert_eq!(diagnostics.components.len(), 2);
}

#[tokio::test]
async fn health_check_registry_exposes_descriptors_by_scope() {
    let mut registry = HealthCheckRegistry::new();
    registry
        .register_with_options(
            "database",
            HealthCheckOptions::required(Some(Duration::from_secs(5)))
                .with_scopes(HealthCheckScopes::readiness_and_diagnostics()),
            || async { HealthComponentReport::healthy("database", "ok") },
        )
        .register_with_options(
            "cache",
            HealthCheckOptions::optional(None).with_scopes(HealthCheckScopes::diagnostics()),
            || async { HealthComponentReport::healthy("cache", "ok") },
        );

    let all = registry.descriptors();
    let readiness = registry.descriptors_for_scope(HealthCheckScope::Readiness);

    assert_eq!(all.len(), 2);
    assert_eq!(all[0].name, "database");
    assert_eq!(all[0].timeout, Some(Duration::from_secs(5)));
    assert_eq!(all[1].requirement, HealthCheckRequirement::Optional);
    assert_eq!(readiness.len(), 1);
    assert_eq!(readiness[0].name, "database");
}

#[tokio::test]
async fn health_check_registry_builder_applies_defaults() {
    let mut builder = HealthCheckRegistryBuilder::new()
        .default_timeout(Some(Duration::from_secs(2)))
        .default_scopes(HealthCheckScopes::diagnostics());
    builder
        .register_required("database", || async {
            HealthComponentReport::healthy("database", "ok")
        })
        .register_optional("cache", || async {
            HealthComponentReport::healthy("cache", "ok")
        });
    let registry = builder.build();

    let descriptors = registry.descriptors();
    assert_eq!(descriptors.len(), 2);
    assert_eq!(descriptors[0].timeout, Some(Duration::from_secs(2)));
    assert!(
        descriptors[0]
            .scopes
            .contains(HealthCheckScope::Diagnostics)
    );
    assert!(!descriptors[0].scopes.contains(HealthCheckScope::Readiness));
    assert_eq!(descriptors[1].requirement, HealthCheckRequirement::Optional);
}

#[tokio::test]
async fn health_check_registry_maps_timeouts_by_requirement() {
    let mut registry = HealthCheckRegistry::new();
    registry
        .register_required("critical", Some(Duration::from_millis(1)), || async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            HealthComponentReport::healthy("critical", "late")
        })
        .register_optional("optional", Some(Duration::from_millis(1)), || async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            HealthComponentReport::healthy("optional", "late")
        });

    let report = registry.run().await;

    assert_eq!(report.components[0].status, HealthStatus::Unhealthy);
    assert_eq!(report.components[1].status, HealthStatus::Degraded);
    assert!(
        report.components[0]
            .message
            .contains("health check timed out")
    );
}

#[tokio::test]
async fn health_check_registry_maps_panics_by_requirement() {
    let mut registry = HealthCheckRegistry::new();
    registry
        .register_required("critical", None, || async {
            panic!("critical health check panic")
        })
        .register_optional("optional", None, || async {
            panic!("optional health check panic")
        });

    let report = registry.run().await;

    assert_eq!(report.components[0].status, HealthStatus::Unhealthy);
    assert_eq!(report.components[0].message, "health check panicked");
    assert_eq!(report.components[1].status, HealthStatus::Degraded);
    assert_eq!(report.components[1].message, "health check panicked");
}

#[test]
fn system_health_report_records_metrics_through_bridge() {
    #[derive(Default)]
    struct Recorder {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl HealthMetricsRecorder for Recorder {
        fn record_health_report(
            &self,
            scope: &'static str,
            status: HealthStatus,
            duration_seconds: f64,
        ) {
            self.events.lock().unwrap().push(format!(
                "report:{scope}:{}:{duration_seconds:.3}",
                status.as_str()
            ));
        }

        fn record_health_component(
            &self,
            scope: &'static str,
            component: &HealthComponentReport,
            duration_seconds: f64,
        ) {
            self.events.lock().unwrap().push(format!(
                "component:{scope}:{}:{}:{duration_seconds:.3}",
                component.name,
                component.status.as_str()
            ));
        }
    }

    let recorder = Recorder::default();
    let report = SystemHealthReport::with_duration(
        vec![
            HealthComponentReport::healthy("database", "ok")
                .with_duration(Duration::from_millis(10)),
            HealthComponentReport::degraded("cache", "fallback")
                .with_duration(Duration::from_millis(20)),
        ],
        Duration::from_millis(25),
    );

    report.record_metrics("diagnostics", &recorder);

    let events = recorder.events.lock().unwrap();
    assert_eq!(
        events.as_slice(),
        [
            "report:diagnostics:degraded:0.025",
            "component:diagnostics:database:healthy:0.010",
            "component:diagnostics:cache:degraded:0.020",
        ]
    );
}
