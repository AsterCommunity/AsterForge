//! Integration test helpers.

use aster_forge_cache::CacheConfig;
use aster_forge_test::temp::SqliteTestDatabase;

/// Builds a clean test [`AppState`](crate::runtime::AppState).
pub async fn setup() -> (
    {{crate_name}}::runtime::AppState,
    SqliteTestDatabase,
) {
    setup_with_config({{crate_name}}::config::AppConfig::default()).await
}

/// Builds a clean test [`AppState`](crate::runtime::AppState) from a customized configuration.
pub async fn setup_with_config(
    mut config: {{crate_name}}::config::AppConfig,
) -> (
    {{crate_name}}::runtime::AppState,
    SqliteTestDatabase,
) {
    let database = SqliteTestDatabase::new("service-state");
    config.database.url = Some(database.url().into());
    config.cache = CacheConfig::default();
    config.logging = aster_forge_logging::LoggingConfig::default();

    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    let state = {{crate_name}}::runtime::assembly::prepare_state(config, clock, None)
        .await
        .expect("runtime state should prepare");
    (state, database)
}

/// Builds state whose logging health reports `health`, as the entrypoint wires its guard.
pub async fn setup_with_logging_health(
    health: aster_forge_logging::SinkHealth,
) -> (
    {{crate_name}}::runtime::AppState,
    SqliteTestDatabase,
) {
    let database = SqliteTestDatabase::new("service-state-logging");
    let mut config = {{crate_name}}::config::AppConfig::default();
    config.database.url = Some(database.url().into());
    config.cache = CacheConfig::default();
    config.logging = aster_forge_logging::LoggingConfig::default();
    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    let state = {{crate_name}}::runtime::assembly::prepare_state(
        config,
        clock,
        Some(std::sync::Arc::new(move || health)),
    )
    .await
    .expect("runtime state should prepare");
    (state, database)
}

/// Creates the standard test Actix app.{% raw %}
#[macro_export]
macro_rules! create_test_app {
    ($state:expr) => {{
        use actix_web::{App, test, web};

        let state = $state;
        let routes_state = state.clone();
        let app = App::new();
        let app = match state.metrics.provider() {
            Some(provider) => app.app_data(web::Data::new(provider)),
            None => app,
        };
        test::init_service(
            app.wrap(actix_web::middleware::Compress::default())
                .wrap(actix_web::middleware::Logger::default())
                .wrap(aster_forge_middleware::request_id::actix::RequestIdMiddleware)
                .wrap(aster_forge_middleware::security_headers::actix::default_headers())
                .wrap(aster_forge_middleware::metrics::actix::MetricsMiddleware)
                .app_data(web::Data::new(state.clone()))
                .app_data(web::Data::from(state.metrics.clone()))
                .app_data(state.metrics_auth.clone())
                .configure(move |cfg| {% endraw %}{{crate_name}}{% raw %}::api::configure(cfg, &routes_state)),
        )
        .await
    }};
}{% endraw %}
