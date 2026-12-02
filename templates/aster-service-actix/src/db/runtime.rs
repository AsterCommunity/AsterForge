//! Database runtime component registration.

use crate::errors::Result;

const DATABASE_SHUTDOWN_DEPENDENCIES: &[&str] = &[
    aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
    aster_forge_mail::MAIL_OUTBOX_COMPONENT,
    aster_forge_audit::AUDIT_MANAGER_COMPONENT,
];

/// Creates the database runtime component used by the product entrypoint.
pub fn database_component(
    db_handles: aster_forge_db::DbHandles,
) -> aster_forge_runtime::RuntimeComponentBundleRegistration<aster_forge_db::DatabaseRuntimeComponent>
{
    aster_forge_db::database_component_after(db_handles, DATABASE_SHUTDOWN_DEPENDENCIES)
}

/// Connects the writer, runs the migrations on it, then attaches the reader.
///
/// DB metrics are recorded when the shared recorder has a provider (the `metrics` feature with
/// Prometheus enabled); otherwise the handles record none.
pub async fn prepare_database_handles(
    database: &crate::config::DatabaseConfig,
    metrics: aster_forge_metrics::SharedMetricsRecorder,
) -> Result<aster_forge_db::DbHandles> {
    let config = aster_forge_db::DatabaseConfig {
        url: database.url.clone(),
        pool_size: database.pool_size,
        retry_count: database.retry_count,
    };
    let mut open = aster_forge_db::Database::connect(&config);
    if let Some(provider) = metrics.provider() {
        let db_metrics = aster_forge_metrics::DbClientMetrics::new(&provider)
            .map_err(|error| crate::errors::AppError::Config(error.to_string()))?;
        open = open.metrics(std::sync::Arc::new(db_metrics));
    }
    let mut db_handles = open.open().await?;

    // TODO(RFC-0001): build the Forge stores from the returned `ForgeReady` once they are
    // `ForgeStore`s.
    {{crate_name}}_migration::run(db_handles.writer())
        .await
        .map_err(|error| crate::errors::AppError::Database(error.to_string()))?;

    db_handles.attach_reader().await?;
    Ok(db_handles)
}
