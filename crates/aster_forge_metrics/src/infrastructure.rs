//! Shared infrastructure schema, instance recorder and one system sampler.
use crate::{
    BoundCounter, BoundUpDownCounter, MetricResult, MetricsProvider, MetricsRecorder,
    RoleReadiness, StreamFailure,
};
use aster_forge_logging::FailureEdge;
use std::{future::Future, pin::Pin, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

crate::product_metrics! {
    struct InfrastructureMetricSet {
        http_requests_total: counter("", "aster.http.server.requests", "aster.http.server.requests under astercosm-metrics/v1.", &["aster.request.outcome"]).with_unit("{request}"),
        http_request_duration_seconds: histogram_with_buckets("", "http.server.request.duration", "http.server.request.duration under astercosm-metrics/v1.", &["http.request.method", "url.scheme", "http.route", "http.response.status_code", "error.type"], &[0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0]).with_unit("s").with_integer_labels(&["http.response.status_code"]),
        http_active: up_down_counter("", "http.server.active_requests", "http.server.active_requests under astercosm-metrics/v1.", &["http.request.method", "url.scheme"]).with_unit("{request}"),
        role_ready: gauge("", "aster.runtime.ready", "Current role ready endpoint result.", &[]).with_unit("{state}"),
        task_handler_active: up_down_counter("", "aster.task.handler.active", "Actually active local task handlers.", &["kind"]).with_unit("{execution}"),
        task_handler_duration: histogram_with_buckets("", "aster.task.handler.duration", "Local handler lifetime; return does not independently prove persistence.", &["kind","result"], &[0.01,0.1,1.0,5.0,15.0,60.0,300.0,900.0,3600.0]).with_unit("s"),
        auth_events_total: counter("", "aster.auth.events", "aster.auth.events under astercosm-metrics/v1.", &["action", "status", "reason"]).with_unit("{event}"),
        application_events_total: counter("", "aster.application.events", "aster.application.events under astercosm-metrics/v1.", &["category", "event", "status"]).with_unit("{event}"),
        config_reloads_total: counter("", "aster.config.reloads", "aster.config.reloads under astercosm-metrics/v1.", &["source", "decision", "status"]).with_unit("{operation}"),
        config_reload_duration_seconds: histogram_with_buckets("", "aster.config.reload.duration", "aster.config.reload.duration under astercosm-metrics/v1.", &["source", "decision", "status"], &[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0]).with_unit("s"),
        config_reload_changed_keys: histogram_with_buckets("", "aster.config.reload.changed_keys", "aster.config.reload.changed_keys under astercosm-metrics/v1.", &["source", "decision", "status"], &[0.0, 1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 500.0]).with_unit("{key}"),
        config_mutations_total: counter("", "aster.config.mutations", "aster.config.mutations under astercosm-metrics/v1.", &["source", "operation", "status"]).with_unit("{operation}"),
        config_mutation_changed_keys: histogram_with_buckets("", "aster.config.mutation.changed_keys", "aster.config.mutation.changed_keys under astercosm-metrics/v1.", &["source", "operation", "status"], &[0.0, 1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0]).with_unit("{key}"),
        background_tasks_total: counter("", "aster.task.transitions", "aster.task.transitions under astercosm-metrics/v1.", &["kind", "status"]).with_unit("{transition}"),
        background_tasks_oldest_age: gauge("", "aster.task.pending.oldest_age", "Age of the oldest durably queued task.", &[]).with_unit("s"),
        task_lease_takeovers: counter("", "aster.task.lease.takeovers", "Expired processing leases successfully reclaimed by this instance.", &["kind"]).with_unit("{takeover}"),
        background_tasks_pending: gauge("", "aster.task.pending", "aster.task.pending under astercosm-metrics/v1.", &[]).with_unit("{task}"),
        background_task_retries_total: counter("", "aster.task.retries", "aster.task.retries under astercosm-metrics/v1.", &["kind"]).with_unit("{retry}"),
        external_operations_total: counter("", "aster.external.operations", "aster.external.operations under astercosm-metrics/v1.", &["system", "operation", "status"]).with_unit("{operation}"),
        external_operation_duration_seconds: histogram_with_buckets("", "aster.external.operation.duration", "aster.external.operation.duration under astercosm-metrics/v1.", &["system", "operation", "status"], &[0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 15.0, 60.0]).with_unit("s"),
        #[cfg(feature = "runtime-health")]
        health_report_status: gauge("", "aster.runtime.health.status", "Aggregate health report: healthy=0, degraded=1, unhealthy=2.", &["scope"]).with_unit("{state}"),
        #[cfg(feature = "runtime-health")]
        health_report_duration_seconds: histogram_with_buckets("", "aster.runtime.health.duration", "aster.runtime.health.duration under astercosm-metrics/v1.", &["scope", "status"], &[0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0]).with_unit("s"),
        #[cfg(feature = "runtime-health")]
        health_component_status: gauge("", "aster.runtime.component.health.status", "Component health: healthy=0, degraded=1, unhealthy=2.", &["scope", "component"]).with_unit("{state}"),
        #[cfg(feature = "runtime-health")]
        health_component_duration_seconds: histogram_with_buckets("", "aster.runtime.component.health.duration", "aster.runtime.component.health.duration under astercosm-metrics/v1.", &["scope", "component", "status"], &[0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0]).with_unit("s"),
        process_memory_rss_bytes: observable_up_down_counter("", "process.memory.usage", "process.memory.usage under astercosm-metrics/v1.", &[]).with_unit("By"),
        process_cpu_time: observable_counter("", "process.cpu.time", "process.cpu.time under astercosm-metrics/v1.", &[]).with_unit("s"),
        uptime_seconds: gauge("", "process.uptime", "process.uptime under astercosm-metrics/v1.", &[]).with_unit("s"),
        observation_failures: observable_counter("", "aster.observability.failures", "aster.observability.failures under astercosm-metrics/v1.", &["component", "operation"]).with_unit("{failure}"),
        #[cfg(feature = "allocator-metrics")]
        process_heap_bytes: gauge("", "aster.process.heap", "aster.process.heap under astercosm-metrics/v1.", &["kind"]).with_unit("By"),
        #[cfg(feature = "otlp")]
        exporter_successes: observable_counter("", "aster.telemetry.exports", "aster.telemetry.exports under astercosm-metrics/v1.", &["exporter"]).with_unit("{export}"),
        #[cfg(feature = "otlp")]
        exporter_failures: observable_counter("", "aster.telemetry.export.failures", "aster.telemetry.export.failures under astercosm-metrics/v1.", &["exporter"]).with_unit("{failure}"),
        #[cfg(feature = "otlp")]
        exporter_dropped_data_points: observable_counter("", "aster.telemetry.export.dropped_data_points", "aster.telemetry.export.dropped_data_points under astercosm-metrics/v1.", &["exporter"]).with_unit("{data_point}"),
        #[cfg(feature = "otlp")]
        exporter_last_success: gauge("", "aster.telemetry.export.last_success", "aster.telemetry.export.last_success under astercosm-metrics/v1.", &["exporter"]).with_unit("s"),
    }
}
const HTTP_METHODS: [&str; 10] = [
    "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "CONNECT", "OPTIONS", "TRACE", "_OTHER",
];
const HTTP_OTHER_METHOD: usize = 9;
const HTTP_SCHEMES: [&str; 2] = ["http", "https"];
const HTTP_OUTCOMES: [&str; 6] = [
    "completed",
    "rejected",
    "auth_rejected",
    "server_error",
    "canceled",
    "transport_error",
];

/// The HTTP label sets fixed at startup, bound once so request recording takes no series-table
/// lock: the outcome counter and active-requests gauge. The request-duration histogram also
/// carries the route and status code and binds per call.
struct HttpBoundSeries {
    requests: [BoundCounter; 6],
    active: [[BoundUpDownCounter; 2]; 10],
}

impl HttpBoundSeries {
    fn bind(metrics: &InfrastructureMetricSet) -> Self {
        let requests = HTTP_OUTCOMES.map(|outcome| metrics.http_requests_total.bind(&[outcome]));
        let active = HTTP_METHODS
            .map(|method| HTTP_SCHEMES.map(|scheme| metrics.http_active.bind(&[method, scheme])));
        Self { requests, active }
    }

    fn request(&self, outcome: &str) -> &BoundCounter {
        let slot = HTTP_OUTCOMES
            .iter()
            .position(|known| *known == outcome)
            .unwrap_or(0);
        self.requests.get(slot).unwrap_or(&self.requests[0])
    }

    fn active(&self, method: &str, scheme: &str) -> &BoundUpDownCounter {
        let method_slot = HTTP_METHODS
            .iter()
            .position(|known| *known == method)
            .unwrap_or(HTTP_OTHER_METHOD);
        let scheme_slot = HTTP_SCHEMES
            .iter()
            .position(|known| *known == scheme)
            .unwrap_or(0);
        self.active
            .get(method_slot)
            .and_then(|schemes| schemes.get(scheme_slot))
            .unwrap_or(&self.active[0][0])
    }
}

impl InfrastructureMetricSet {
    fn new(provider: &MetricsProvider) -> MetricResult<Self> {
        let metrics = Self::register(provider)?;
        let http = HttpBoundSeries::bind(&metrics);
        for request in &http.requests {
            request.inc(0);
        }
        for methods in &http.active {
            for active in methods {
                active.add(0);
            }
        }
        Ok(metrics)
    }
    fn record_http_request(
        &self,
        http: &HttpBoundSeries,
        method: &str,
        scheme: &str,
        route: &str,
        status: u16,
        duration_seconds: f64,
    ) {
        let metrics = self;

        let method = normalized_http_method(method);
        let outcome = match status {
            401 | 403 => "auth_rejected",
            400..=499 => "rejected",
            500..=599 => "server_error",
            _ => "completed",
        };
        http.request(outcome).inc(1);
        let status = if status == 0 {
            String::new()
        } else {
            status.to_string()
        };
        metrics
            .http_request_duration_seconds
            .bind(&[
                method,
                scheme,
                route,
                &status,
                if status.starts_with('5') {
                    status.as_str()
                } else {
                    ""
                },
            ])
            .observe(duration_seconds);
    }
    fn record_auth_event(&self, action: &'static str, status: &'static str, reason: &'static str) {
        let metrics = self;

        metrics
            .auth_events_total
            .bind(&[action, status, reason])
            .inc(1);
    }

    fn record_application_event(
        &self,
        category: &'static str,
        event: &'static str,
        status: &'static str,
    ) {
        let metrics = self;

        metrics
            .application_events_total
            .bind(&[category, event, status])
            .inc(1);
    }

    fn record_config_reload(
        &self,
        source: &'static str,
        decision: &'static str,
        status: &'static str,
        changed_keys: u64,
        duration_seconds: f64,
    ) {
        let metrics = self;

        metrics
            .config_reloads_total
            .bind(&[source, decision, status])
            .inc(1);
        metrics
            .config_reload_duration_seconds
            .bind(&[source, decision, status])
            .observe(duration_seconds);
        metrics
            .config_reload_changed_keys
            .bind(&[source, decision, status])
            .observe(metric_u64(changed_keys));
    }

    fn record_config_mutation(
        &self,
        source: &'static str,
        operation: &'static str,
        status: &'static str,
        changed_keys: u64,
    ) {
        let metrics = self;

        metrics
            .config_mutations_total
            .bind(&[source, operation, status])
            .inc(1);
        metrics
            .config_mutation_changed_keys
            .bind(&[source, operation, status])
            .observe(metric_u64(changed_keys));
    }

    fn record_background_task_transition(&self, kind: &'static str, status: &'static str) {
        let metrics = self;

        metrics.background_tasks_total.bind(&[kind, status]).inc(1);
        if status == "retry" {
            metrics.background_task_retries_total.bind(&[kind]).inc(1);
        }
    }

    fn set_background_tasks_oldest_age_seconds(&self, seconds: f64) {
        self.background_tasks_oldest_age.bind(&[]).set(seconds);
    }
    fn record_task_lease_takeover(&self, kind: &'static str) {
        self.task_lease_takeovers.bind(&[kind]).inc(1);
    }

    fn set_background_tasks_pending(&self, pending: u64) {
        let metrics = self;

        metrics
            .background_tasks_pending
            .bind(&[])
            .set(metric_u64(pending));
    }

    fn record_external_operation(
        &self,
        system: &'static str,
        operation: &'static str,
        status: &'static str,
        duration_seconds: f64,
    ) {
        let metrics = self;

        metrics
            .external_operations_total
            .bind(&[system, operation, status])
            .inc(1);
        metrics
            .external_operation_duration_seconds
            .bind(&[system, operation, status])
            .observe(duration_seconds);
    }

    /// Records an aggregate health report into the shared Prometheus registry.
    #[cfg(feature = "runtime-health")]
    fn record_health_report(
        &self,
        scope: &'static str,
        status_label: &'static str,
        status_value: f64,
        duration_seconds: f64,
    ) {
        let metrics = self;

        metrics
            .health_report_status
            .bind(&[scope])
            .set(status_value);
        metrics
            .health_report_duration_seconds
            .bind(&[scope, status_label])
            .observe(duration_seconds);
    }

    /// Records one health component into the shared Prometheus registry.
    #[cfg(feature = "runtime-health")]
    fn record_health_component(
        &self,
        scope: &'static str,
        component: &'static str,
        status_label: &'static str,
        status_value: f64,
        duration_seconds: f64,
    ) {
        let metrics = self;

        metrics
            .health_component_status
            .bind(&[scope, component])
            .set(status_value);
        metrics
            .health_component_duration_seconds
            .bind(&[scope, component, status_label])
            .observe(duration_seconds);
    }
}
#[expect(
    clippy::cast_precision_loss,
    reason = "Prometheus gauges and histograms use f64 samples; large integer observations are diagnostic approximations."
)]
fn metric_u64(value: u64) -> f64 {
    value as f64
}

/// Shared-schema recorder for infrastructure signals: database queries, allocator stats and
/// (with `runtime-health`) component health, plus a process uptime gauge.
#[derive(Clone)]
pub struct InfrastructureMetricsRecorder {
    provider: MetricsProvider,
    metrics: Arc<InfrastructureMetricSet>,
    http: Arc<HttpBoundSeries>,
    started_at: Instant,
}
impl InfrastructureMetricsRecorder {
    /// # Errors
    /// Returns an error if the shared schema cannot be registered atomically on this provider.
    pub fn new(provider: MetricsProvider) -> MetricResult<Self> {
        let metrics = Arc::new(InfrastructureMetricSet::new(&provider)?);
        let http = Arc::new(HttpBoundSeries::bind(&metrics));
        Ok(Self {
            provider,
            metrics,
            http,
            started_at: Instant::now(),
        })
    }
    /// Exposes the underlying provider for endpoint injection and lifecycle management.
    #[must_use]
    pub fn provider(&self) -> &MetricsProvider {
        &self.provider
    }
}
impl MetricsRecorder for InfrastructureMetricsRecorder {
    fn enabled(&self) -> bool {
        self.provider.enabled()
    }
    fn provider(&self) -> Option<MetricsProvider> {
        Some(self.provider.clone())
    }
    #[cfg(feature = "runtime-health")]
    fn record_health(&self, scope: &'static str, report: &aster_forge_runtime::SystemHealthReport) {
        report.record_metrics(scope, self);
    }
    fn record_http_request(
        &self,
        method: &str,
        scheme: &str,
        route: &str,
        status: u16,
        duration_seconds: f64,
    ) {
        self.metrics.record_http_request(
            &self.http,
            method,
            scheme,
            route,
            status,
            duration_seconds,
        );
    }

    fn record_http_stream_failure(
        &self,
        method: &str,
        scheme: &str,
        route: &str,
        status: u16,
        duration: f64,
        failure: StreamFailure,
    ) {
        let (outcome, error_type) = match failure {
            StreamFailure::Cancelled => ("canceled", "canceled"),
            StreamFailure::Transport => ("transport_error", "other"),
        };
        self.http.request(outcome).inc(1);
        let status = if status == 0 {
            String::new()
        } else {
            status.to_string()
        };
        self.metrics
            .http_request_duration_seconds
            .bind(&[
                normalized_http_method(method),
                scheme,
                route,
                &status,
                error_type,
            ])
            .observe(duration);
    }
    fn role_readiness(&self, readiness: RoleReadiness) {
        let value = match readiness {
            RoleReadiness::Ready => 1.0,
            RoleReadiness::NotReady => 0.0,
        };
        self.metrics.role_ready.bind(&[]).set(value);
    }
    fn task_handler_active(&self, kind: &'static str, delta: i64) {
        self.metrics.task_handler_active.bind(&[kind]).add(delta);
    }
    fn task_handler_finished(&self, kind: &'static str, result: &'static str, seconds: f64) {
        self.metrics
            .task_handler_duration
            .bind(&[kind, result])
            .observe(seconds);
    }
    fn http_active(&self, method: &str, scheme: &str, delta: i64) {
        self.http
            .active(normalized_http_method(method), scheme)
            .add(delta);
    }
    fn record_auth_event(&self, action: &'static str, status: &'static str, reason: &'static str) {
        self.metrics.record_auth_event(action, status, reason);
    }

    fn record_application_event(
        &self,
        category: &'static str,
        event: &'static str,
        status: &'static str,
    ) {
        self.metrics
            .record_application_event(category, event, status);
    }

    fn record_config_reload(
        &self,
        source: &'static str,
        decision: &'static str,
        status: &'static str,
        changed_keys: u64,
        duration_seconds: f64,
    ) {
        self.metrics
            .record_config_reload(source, decision, status, changed_keys, duration_seconds);
    }

    fn record_config_mutation(
        &self,
        source: &'static str,
        operation: &'static str,
        status: &'static str,
        changed_keys: u64,
    ) {
        self.metrics
            .record_config_mutation(source, operation, status, changed_keys);
    }

    fn record_background_task_transition(&self, kind: &'static str, status: &'static str) {
        self.metrics.record_background_task_transition(kind, status);
    }

    fn set_background_tasks_oldest_age_seconds(&self, seconds: f64) {
        self.metrics
            .set_background_tasks_oldest_age_seconds(seconds);
    }
    fn record_task_lease_takeover(&self, kind: &'static str) {
        self.metrics.record_task_lease_takeover(kind);
    }

    fn set_background_tasks_pending(&self, pending: u64) {
        self.metrics.set_background_tasks_pending(pending);
    }

    fn record_external_operation(
        &self,
        system: &'static str,
        operation: &'static str,
        status: &'static str,
        duration_seconds: f64,
    ) {
        self.metrics
            .record_external_operation(system, operation, status, duration_seconds);
    }

    fn system_metrics_updater_task(
        &self,
        shutdown_token: CancellationToken,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send + 'static>>> {
        if !self.provider.enabled() {
            return None;
        }
        Some(Box::pin(system_metrics_updater_task(
            self.clone(),
            shutdown_token,
        )))
    }
}

#[cfg(feature = "runtime-health")]
impl aster_forge_runtime::HealthMetricsRecorder for InfrastructureMetricsRecorder {
    fn record_health_report(
        &self,
        scope: &'static str,
        status: aster_forge_runtime::HealthStatus,
        duration_seconds: f64,
    ) {
        self.metrics.record_health_report(
            scope,
            status.as_str(),
            health_status_value(status.as_str()),
            duration_seconds,
        );
    }

    fn record_health_component(
        &self,
        scope: &'static str,
        component: &aster_forge_runtime::HealthComponentReport,
        duration_seconds: f64,
    ) {
        self.metrics.record_health_component(
            scope,
            component.name,
            component.status.as_str(),
            health_status_value(component.status.as_str()),
            duration_seconds,
        );
    }
}

#[cfg(feature = "runtime-health")]
fn health_status_value(status: &'static str) -> f64 {
    match status {
        "healthy" => 0.0,
        "degraded" => 1.0,
        _ => 2.0,
    }
}

async fn system_metrics_updater_task(
    recorder: InfrastructureMetricsRecorder,
    shutdown: CancellationToken,
) {
    let sampler = Arc::new(parking_lot::Mutex::new(SystemSampler::default()));
    // Every tick samples again, so a sampler that keeps panicking warns once (#294).
    let sampler_failing = FailureEdge::default();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! { biased; () = shutdown.cancelled() => break, _ = interval.tick() => {} }
        if !recorder.provider.enabled() {
            break;
        }
        let sampler = sampler.clone();
        let sample_recorder = recorder.clone();
        let task = tokio::task::spawn_blocking(move || {
            sample_system_metrics(&sample_recorder, &mut sampler.lock(), sysinfo::System::new);
        });
        if task.await.is_ok() {
            if sampler_failing.recovered() == aster_forge_logging::Recovery::RunEnded {
                aster_forge_logging::info!("system metrics sampler recovered");
            }
        } else {
            recorder.provider.record_collection_failure();
            if sampler_failing.failed() == aster_forge_logging::FailureRun::Started {
                aster_forge_logging::warn!("system metrics sampler failed");
            } else {
                aster_forge_logging::debug!("system metrics sampler failed");
            }
        }
    }
}

/// The sampler's `sysinfo` handle, created on the first tick that can create it.
#[derive(Default)]
struct SystemSampler {
    system: Option<sysinfo::System>,
    /// Initialization is retried every tick, so a failing one warns once (#294).
    initialization_failing: FailureEdge,
}

fn sample_system_metrics(
    recorder: &InfrastructureMetricsRecorder,
    sampler: &mut SystemSampler,
    initialize: impl FnOnce() -> Result<sysinfo::System, sysinfo::Error>,
) {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate};

    let metrics = &recorder.metrics;

    if sampler.system.is_none() {
        match initialize() {
            Ok(initialized) => {
                sampler.system = Some(initialized);
                if sampler.initialization_failing.recovered()
                    == aster_forge_logging::Recovery::RunEnded
                {
                    aster_forge_logging::info!("system metrics sampler initialization recovered");
                }
            }
            Err(error) => {
                recorder.provider.record_collection_failure();
                if sampler.initialization_failing.failed()
                    == aster_forge_logging::FailureRun::Started
                {
                    aster_forge_logging::warn!(
                        error = &error as &dyn std::error::Error,
                        "system metrics sampler initialization failed; retrying next interval"
                    );
                } else {
                    aster_forge_logging::debug!(
                        error = &error as &dyn std::error::Error,
                        "system metrics sampler initialization failed; retrying next interval"
                    );
                }
            }
        }
    }
    if let Some(system) = &mut sampler.system {
        let pid = Pid::from_u32(std::process::id());
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_memory().with_cpu(),
        );
        if let Some(process) = system.process(pid) {
            metrics
                .process_memory_rss_bytes
                .bind(&[])
                .set(metric_u64(process.memory()));
            metrics
                .process_cpu_time
                .bind(&[])
                .set(metric_u64(process.accumulated_cpu_time()) / 1000.0);
        }
    }
    metrics
        .observation_failures
        .bind(&["metrics", "record"])
        .set(metric_u64(recorder.provider.observation_failures()));
    metrics
        .observation_failures
        .bind(&["metrics", "collect"])
        .set(metric_u64(recorder.provider.collection_failures()));
    metrics
        .uptime_seconds
        .bind(&[])
        .set(recorder.started_at.elapsed().as_secs_f64());
    #[cfg(feature = "otlp")]
    if let Some(diagnostics) = recorder.provider.otlp_diagnostics() {
        let snapshot = diagnostics.snapshot();
        metrics
            .exporter_successes
            .bind(&["otlp"])
            .set(metric_u64(snapshot.successes));
        metrics
            .exporter_failures
            .bind(&["otlp"])
            .set(metric_u64(snapshot.failures));
        metrics
            .exporter_dropped_data_points
            .bind(&["otlp"])
            .set(metric_u64(snapshot.dropped_data_points));
        metrics
            .exporter_last_success
            .bind(&["otlp"])
            .set(metric_u64(snapshot.last_success_unix_seconds));
    }
    #[cfg(feature = "allocator-metrics")]
    {
        let stats = aster_forge_alloc::stats();
        for (kind, value) in [
            ("allocated", stats.allocated_bytes),
            ("peak", stats.peak_bytes),
            ("resident", stats.resident_bytes),
        ] {
            if let Some(bytes) = value {
                metrics
                    .process_heap_bytes
                    .bind(&[kind])
                    .set(metric_u64(bytes));
            }
        }
    }
}

#[cfg(all(test, feature = "backend-prometheus"))]
#[expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn recorder_provider_shares_ownership_and_closed_updater_stops() {
        let noop = InfrastructureMetricsRecorder::new(MetricsProvider::builder().build().unwrap())
            .unwrap();
        assert!(!noop.enabled());
        assert!(
            noop.system_metrics_updater_task(CancellationToken::new())
                .is_none()
        );
        let provider = MetricsProvider::builder()
            .with_prometheus()
            .unwrap()
            .build()
            .unwrap();
        let recorder = InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
        assert!(recorder.provider().enabled());
        let injected = MetricsRecorder::provider(&recorder).unwrap();
        assert_eq!(injected.descriptors(), provider.descriptors());
        let updater = recorder
            .system_metrics_updater_task(CancellationToken::new())
            .unwrap();
        injected.shutdown(Duration::from_secs(1)).await.unwrap();
        assert!(!provider.enabled());
        tokio::time::timeout(Duration::from_secs(1), updater)
            .await
            .unwrap();
    }

    #[cfg(feature = "otlp")]
    #[tokio::test]
    async fn sampler_exports_local_failure_snapshots_without_adding_them_again() {
        let (builder, diagnostics) = MetricsProvider::builder()
            .with_prometheus()
            .unwrap()
            .with_otlp(crate::OtlpMetricsConfig {
                endpoint: "http://127.0.0.1:0/v1/metrics".into(),
                headers: std::collections::BTreeMap::new(),
                timeout: Duration::from_millis(100),
                interval: Duration::from_mins(1),
                max_request_bytes: 1024 * 1024,
                max_response_bytes: 1024,
                outbound_http: crate::otlp::tests::outbound_http(),
            })
            .unwrap();
        let provider = builder.build().unwrap();
        let recorder = InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
        assert!(matches!(
            provider.force_flush(Duration::from_secs(1)).await,
            Err(crate::MetricError::Export)
        ));
        assert_eq!(diagnostics.snapshot().failures, 1);
        recorder.metrics.process_cpu_time.bind(&[]).set(f64::NAN);
        for count in 1..=2 {
            sample_system_metrics(&recorder, &mut SystemSampler::default(), || {
                Err(sysinfo::Error::Unsupported)
            });
            let output = provider
                .export_prometheus(Duration::from_secs(1))
                .await
                .unwrap();
            assert!(output.contains("aster_telemetry_exports_total{exporter=\"otlp\"} 0"));
            assert!(output.contains("aster_telemetry_export_failures_total{exporter=\"otlp\"} 1"));
            assert!(
                output.contains(
                    "aster_telemetry_export_dropped_data_points_total{exporter=\"otlp\"} 0"
                )
            );
            assert!(
                output.contains("aster_telemetry_export_last_success_seconds{exporter=\"otlp\"} 0")
            );
            assert!(output.contains(
                "aster_observability_failures_total{component=\"metrics\",operation=\"record\"} 1"
            ));
            assert!(output.contains(&format!("aster_observability_failures_total{{component=\"metrics\",operation=\"collect\"}} {count}")));
            assert!(!output.contains("127.0.0.1"));
        }
        assert!(matches!(
            provider.shutdown(Duration::from_secs(1)).await,
            Err(crate::MetricError::Shutdown)
        ));
    }

    #[cfg(feature = "otlp")]
    #[tokio::test]
    async fn sampler_exports_dropped_data_point_snapshots() {
        let (endpoint, received) = crate::otlp::tests::receiver("200 OK", Vec::new());
        let (builder, diagnostics) = MetricsProvider::builder()
            .with_prometheus()
            .unwrap()
            .with_otlp(crate::OtlpMetricsConfig {
                endpoint,
                headers: std::collections::BTreeMap::from([(
                    "authorization".to_owned(),
                    "static-secret".to_owned(),
                )]),
                timeout: Duration::from_millis(250),
                interval: Duration::from_mins(1),
                max_request_bytes: 1024 * 1024,
                max_response_bytes: 1024,
                outbound_http: crate::otlp::tests::outbound_http(),
            })
            .unwrap();
        let provider = builder.build().unwrap();
        let recorder = InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
        let handle = provider
            .register_batch(&[crate::MetricDescriptor::counter(
                "test",
                "overflow",
                "Overflow.",
                &[],
            )])
            .unwrap()
            .remove(0);
        crate::ProductCounter::from_handle(handle)
            .unwrap()
            .bind(&[])
            .inc(u64::MAX);
        provider
            .force_flush(Duration::from_secs(2))
            .await
            .expect("the snapshot exports the remaining data points");
        received.join().unwrap();
        assert_eq!(diagnostics.snapshot().dropped_data_points, 1);
        sample_system_metrics(&recorder, &mut SystemSampler::default(), || {
            Err(sysinfo::Error::Unsupported)
        });
        let output = provider
            .export_prometheus(Duration::from_secs(1))
            .await
            .unwrap();
        assert!(
            output
                .contains("aster_telemetry_export_dropped_data_points_total{exporter=\"otlp\"} 1")
        );
        assert!(output.contains("aster_telemetry_exports_total{exporter=\"otlp\"} 1"));
        assert!(matches!(
            provider.shutdown(Duration::from_secs(1)).await,
            Err(crate::MetricError::Shutdown)
        ));
    }

    #[tokio::test]
    async fn system_initialization_retries_without_blocking_other_samples() {
        use aster_forge_logging::{Level, test_support::CapturedLogs};

        let provider = MetricsProvider::builder()
            .with_prometheus()
            .unwrap()
            .build()
            .unwrap();
        let recorder = InfrastructureMetricsRecorder::new(provider.clone()).unwrap();
        let mut sampler = SystemSampler::default();
        let mut initialization_attempts = 0;
        let logs = CapturedLogs::new();

        for error in [
            sysinfo::Error::Unsupported,
            std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
        ] {
            logs.capture(|| {
                sample_system_metrics(&recorder, &mut sampler, || {
                    initialization_attempts += 1;
                    Err(error)
                });
            });
            assert!(sampler.system.is_none());
            let output = provider
                .export_prometheus(Duration::from_secs(1))
                .await
                .unwrap();
            assert!(sample_value(&output, "process_uptime_seconds") > 0.0);
            assert!(
                !output
                    .lines()
                    .any(|line| line.starts_with("process_memory_usage_bytes "))
            );
            assert!(
                !output
                    .lines()
                    .any(|line| line.starts_with("process_cpu_time_seconds_total "))
            );
            #[cfg(feature = "allocator-metrics")]
            {
                // Each `AllocStats` field the build has is its own series, never relabelled: the
                // system allocator reports a peak, jemalloc-stats a resident size (#614).
                assert!(output.contains("aster_process_heap_bytes{kind=\"allocated\"}"));
                let peak = output.contains("aster_process_heap_bytes{kind=\"peak\"}");
                let resident = output.contains("aster_process_heap_bytes{kind=\"resident\"}");
                assert!(peak != resident, "{output}");
                assert!(!output.contains("peak_or_resident"), "{output}");
            }
        }

        logs.capture(|| {
            sample_system_metrics(&recorder, &mut sampler, || {
                initialization_attempts += 1;
                sysinfo::System::new()
            });
        });
        assert!(sampler.system.is_some());
        logs.capture(|| {
            sample_system_metrics(&recorder, &mut sampler, || {
                initialization_attempts += 1;
                Err(sysinfo::Error::Unsupported)
            });
        });
        assert_eq!(initialization_attempts, 3, "reuse the initialized system");

        // Two failed initializations: one WARN, one DEBUG; then one INFO for the recovery.
        let events = logs.events();
        let levels: Vec<Level> = events.iter().map(|event| event.level).collect();
        assert_eq!(levels, [Level::Warn, Level::Debug, Level::Info]);
        assert!(
            events[..2]
                .iter()
                .all(|event| event.field("error").is_some())
        );
        assert_eq!(
            events[2].message,
            "system metrics sampler initialization recovered"
        );

        let output = provider
            .export_prometheus(Duration::from_secs(1))
            .await
            .unwrap();
        assert!(sample_value(&output, "process_memory_usage_bytes") > 0.0);
        assert!(sample_value(&output, "process_cpu_time_seconds_total") >= 0.0);
        provider.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    fn sample_value(output: &str, name: &str) -> f64 {
        output
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("missing sample {name}: {output}"))
            .parse()
            .unwrap()
    }
}

/// Finite HTTP method vocabulary shared by adapters and the recorder.
#[must_use]
pub fn normalized_http_method(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "CONNECT" => "CONNECT",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        _ => "_OTHER",
    }
}
