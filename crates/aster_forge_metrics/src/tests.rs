use super::*;

#[test]
fn noop_metrics_reports_disabled() {
    let recorder = NoopMetrics::new();

    assert!(!recorder.enabled());
    recorder.record_http_request("GET", "http", "/health", 200, 0.01);
    recorder.record_auth_event("login", "ok", "password");
    recorder.record_application_event("config", "updated", "ok");
    recorder.record_config_reload("api", "reloaded", "ok", 2, 0.01);
    recorder.record_config_mutation("api", "upsert", "ok", 1);
    recorder.record_background_task_transition("cleanup", "completed");
    recorder.set_background_tasks_pending(2);
    recorder.set_background_tasks_oldest_age_seconds(1.0);
    recorder.record_task_lease_takeover("cleanup");
    recorder.record_external_operation("oidc", "token", "ok", 0.02);
    assert!(
        recorder
            .system_metrics_updater_task(CancellationToken::new())
            .is_none()
    );
}

#[test]
fn histogram_descriptor_preserves_explicit_buckets() {
    let descriptor = MetricDescriptor::histogram_with_buckets(
        "worker",
        "duration_seconds",
        "Worker duration.",
        &["kind"],
        &[0.1, 1.0],
    );

    assert_eq!(descriptor.kind, MetricKind::Histogram);
    assert_eq!(descriptor.labels, &["kind"]);
    assert_eq!(descriptor.buckets, &[0.1, 1.0]);
}

mod instance;
