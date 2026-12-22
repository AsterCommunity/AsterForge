//! Runtime component assembly.
//!
//! This module mirrors the shape used by Aster products: prepare product state, then register the
//! HTTP service and domain components into `AsterRuntime`.

use actix_web::web;

use crate::errors::Result;

/// Prepares all resources needed by the runtime component graph.
///
/// `clock` is the process's one clock: the entrypoint builds it over `SystemClock`, and a test can
/// pass one over a `ManualClock`. The Forge stores read it; when the service reads the time itself,
/// keep a clone in `AppState` instead of building another clock.
pub async fn prepare_state(
    config: crate::config::AppConfig,
    clock: aster_forge_db::clock::Clock,
    logging_health: Option<crate::runtime::LoggingHealth>,
) -> Result<crate::runtime::AppState> {
    let metrics = crate::runtime::metrics::create_metrics_recorder(&config.observability)?;
    let metrics_auth = crate::runtime::metrics::create_metrics_auth(&config.observability);
    // This process's runtime id, generated once: the mail outbox records it as `claimed_by`, and
    // config sync filters its own notifications with it.
    let instance = aster_forge_utils::id::RuntimeId::generate();
    let database = crate::db::runtime::prepare_database_handles(
        &config
            .database
            .clone()
            .resolve(crate::config::DEFAULT_DATABASE_URL)?,
        metrics.clone(),
        instance.clone(),
        clock,
    )
    .await?;
    // Cache degradations are counted when the shared recorder has a provider (the `metrics`
    // feature with Prometheus enabled); otherwise the cache reports none.
    let cache_metrics = match metrics.provider() {
        Some(provider) => aster_forge_cache::CacheMetrics::new(std::sync::Arc::new(
            aster_forge_metrics::CacheClientMetrics::new(&provider)
                .map_err(|error| crate::errors::AppError::Config(error.to_string()))?,
        )),
        None => aster_forge_cache::CacheMetrics::disabled(),
    };
    let cache = aster_forge_cache::create_cache(
        &config.cache,
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        cache_metrics,
    )
    .await?;
    let config_sync = aster_forge_config::system::build_config_sync_runtime(
        &config.config_sync,
        crate::PRODUCT_NAMESPACE,
        instance.clone(),
    )?;
    // The SMTP sender reads the runtime mail settings before each send; the in-memory sender is
    // test support only (`aster_forge_mail::testing`, #615).
    let mail_sender = aster_forge_mail::smtp_sender(
        crate::services::mail_outbox_service::mail_settings,
        aster_forge_mail::MailSendTimeout::DEFAULT,
    );

    let mut state = crate::runtime::AppState::new(
        config,
        database,
        cache,
        config_sync,
        metrics,
        mail_sender,
        metrics_auth,
    )?;
    state.logging_health = logging_health;
    Ok(state)
}

/// Assembles and runs the Forge runtime.
pub async fn run(state: crate::runtime::AppState) -> std::io::Result<()> {
    let host = state.config.server.host.clone();
    let port = state.config.server.port;
    let workers = state.config.server.workers;
    let state = web::Data::new(state);
    let metrics_data: web::Data<dyn aster_forge_metrics::MetricsRecorder> =
        web::Data::from(state.get_ref().metrics.clone());
    let app_state = state.get_ref();

    let provider = app_state.metrics.provider();
    let result = aster_forge_runtime::AsterRuntime::builder()
        .component(crate::api::http::http_component(
            crate::api::http::HttpRuntimeConfig {
                host: host.as_str(),
                port,
                workers,
            },
            state.clone(),
            metrics_data,
        ))?
        .component(crate::tasks::runtime::background_tasks_component(
            app_state.metrics.clone(),
        ))
        .component(crate::services::mail_outbox_service::runtime::mail_runtime_component(app_state))
        .component(crate::services::audit_service::runtime::audit_runtime_component(app_state))
        .component(crate::db::runtime::database_component(
            app_state.db_handles.clone(),
        ))
        .run()
        .await
        .map_err(to_io_error)
        .and_then(std::convert::identity);
    if let Some(provider) = provider {
        let shutdown = provider
            .shutdown(std::time::Duration::from_secs(10))
            .await
            .map_err(to_io_error);
        if result.is_ok() {
            shutdown?;
        }
    }
    result
}

fn to_io_error(error: impl ToString) -> std::io::Error {
    std::io::Error::other(error.to_string())
}
