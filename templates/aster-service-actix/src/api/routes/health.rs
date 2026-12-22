//! Health API routes.

use actix_web::{HttpResponse, Scope, web};
use aster_forge_runtime::{HealthComponentReport, SystemHealthReport};

use crate::api::response::StatusResponse;

/// Returns the health route scope.
///
/// The Prometheus scrape resource is mounted only when the `metrics` feature is compiled and
/// `observability.prometheus.enabled` is set. It is always wrapped by the scrape checker that the
/// HTTP component registers as app data, which is a passthrough until
/// `observability.prometheus.basic_auth` is enabled.
pub fn routes(state: &crate::runtime::AppState) -> Scope {
    let scope = web::scope("/health")
        .route("", web::get().to(health))
        .route("", web::head().to(health))
        .route("/ready", web::get().to(ready))
        .route("/ready", web::head().to(ready));

    #[cfg(feature = "metrics")]
    if state.config.observability.prometheus.enabled {
        return scope.service(
            aster_forge_observability::actix::prometheus_resource("/metrics")
                .wrap(aster_forge_middleware::metrics_auth::actix::MetricsBasicAuthMiddleware),
        );
    }
    #[cfg(not(feature = "metrics"))]
    let _ = state;
    scope
}

#[aster_forge_api_docs_macros::path(
    get,
    path = "/health",
    tag = "health",
    responses(
        (status = 200, description = "Service health status", body = StatusResponse)
    )
)]
pub async fn health() -> HttpResponse {
    HttpResponse::Ok().json(StatusResponse {
        service: env!("CARGO_PKG_NAME"),
        status: "ok",
    })
}

#[aster_forge_api_docs_macros::path(
    get,
    path = "/health/ready",
    tag = "health",
    responses(
        (status = 200, description = "Service is ready", body = StatusResponse),
        (status = 503, description = "Service dependency is not ready", body = StatusResponse)
    )
)]
pub async fn ready(state: web::Data<crate::runtime::AppState>) -> HttpResponse {
    let started = std::time::Instant::now();
    let mut component_reports = vec![
        check_database(state.get_ref()).await,
        check_cache(state.get_ref()).await,
    ];
    if let Some(logging_health) = state.logging_health.as_ref() {
        component_reports.push(check_logging(logging_health.as_ref()));
    }
    let report = SystemHealthReport::with_duration(component_reports, started.elapsed());
    #[cfg(feature = "metrics")]
    state.metrics.record_health(
        aster_forge_runtime::HealthCheckScope::Readiness.as_str(),
        &report,
    );

    let ready = report
        .components
        .iter()
        .all(|component| !component.status.is_issue());
    let response = StatusResponse {
        service: env!("CARGO_PKG_NAME"),
        status: if ready { "ready" } else { "not_ready" },
    };

    if ready {
        HttpResponse::Ok().json(response)
    } else {
        HttpResponse::ServiceUnavailable().json(response)
    }
}

async fn check_database(state: &crate::runtime::AppState) -> HealthComponentReport {
    match state
        .db_handles
        .reader()
        .ping()
        .await
        .map_err(aster_forge_db::DbError::from)
    {
        Ok(()) => HealthComponentReport::healthy("database", "database ping succeeded"),
        Err(error) => {
            HealthComponentReport::unhealthy("database", format!("database ping failed: {error}"))
        }
    }
}

async fn check_cache(state: &crate::runtime::AppState) -> HealthComponentReport {
    match state.cache.health_check().await {
        Ok(()) => HealthComponentReport::healthy("cache", "cache health check succeeded"),
        Err(error) => {
            HealthComponentReport::unhealthy("cache", format!("cache health check failed: {error}"))
        }
    }
}

/// Reports the logging guard's cumulative sink counters: zero lost lines is healthy; any dropped
/// line or refused write degrades readiness until the service is restarted from a working sink.
fn check_logging(
    health: &(dyn Fn() -> aster_forge_logging::SinkHealth + Send + Sync),
) -> HealthComponentReport {
    let sink = health();
    if sink == aster_forge_logging::SinkHealth::default() {
        HealthComponentReport::healthy("logging", "log outputs accepted every line")
    } else {
        HealthComponentReport::degraded(
            "logging",
            format!(
                "log outputs dropped {} lines and refused {} writes",
                sink.dropped_lines, sink.write_errors
            ),
        )
    }
}
