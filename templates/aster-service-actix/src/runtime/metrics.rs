//! Product feature policy and explicit metrics resource construction.
use aster_forge_metrics::{
    InfrastructureMetricsRecorder, MetricsProvider, ObservabilityConfig, SharedMetricsRecorder,
};
use aster_forge_middleware::basic_auth::actix::BasicRealm;
use aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth;
use std::sync::Arc;

/// Builds the shared recorder; the Prometheus reader exists only when the `metrics` feature is
/// compiled and `observability.prometheus.enabled` is set.
pub fn create_metrics_recorder(
    observability: &ObservabilityConfig,
) -> crate::errors::Result<SharedMetricsRecorder> {
    let builder = MetricsProvider::builder();
    #[cfg(feature = "metrics")]
    let builder = if observability.prometheus.enabled {
        builder
            .with_prometheus()
            .map_err(|error| crate::errors::AppError::Config(error.to_string()))?
    } else {
        builder
    };
    #[cfg(not(feature = "metrics"))]
    let _ = observability;
    let provider = builder
        .build()
        .map_err(|error| crate::errors::AppError::Config(error.to_string()))?;
    if !provider.enabled() {
        return Ok(aster_forge_metrics::NoopMetrics::arc());
    }
    Ok(Arc::new(
        InfrastructureMetricsRecorder::new(provider)
            .map_err(|error| crate::errors::AppError::Config(error.to_string()))?,
    ))
}

/// The realm the scrape route's Basic challenge names, checked at compile time.
const METRICS_REALM: BasicRealm = BasicRealm::new(concat!(env!("CARGO_PKG_NAME"), " metrics"));

/// Builds the process-wide scrape checker from the validated observability section.
///
/// Call this once per process: clones share one password-work budget, so building it inside the
/// `HttpServer::new` factory would multiply that budget by the worker count. A missing
/// `basic_auth` section yields a disabled passthrough.
pub fn create_metrics_auth(
    observability: &ObservabilityConfig,
) -> actix_web::web::Data<MetricsBasicAuth> {
    actix_web::web::Data::new(MetricsBasicAuth::new(
        observability
            .prometheus
            .basic_auth
            .clone()
            .unwrap_or_default(),
        METRICS_REALM,
    ))
}
