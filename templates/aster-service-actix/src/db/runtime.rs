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
) -> aster_forge_runtime::RuntimeComponentBundleRegistration<
    aster_forge_runtime::DatabaseRuntimeComponent,
> {
    aster_forge_runtime::database_component_after(db_handles, DATABASE_SHUTDOWN_DEPENDENCIES)
}

/// The database handles and the Forge stores built from the verified migrations.
pub struct PreparedDatabase {
    /// Database reader/writer handles.
    pub handles: aster_forge_db::DbHandles,
    /// The audit log store, over the verified writer connection.
    pub audit: aster_forge_audit::AuditLogStore,
    /// The mail outbox store, over the verified writer connection.
    pub mail_outbox: aster_forge_mail::MailOutboxStore,
}

/// Connects the writer, runs the migrations on it, builds the Forge stores from the verified
/// result, then attaches the reader. `instance` is the process's runtime id.
///
/// DB metrics are recorded when the shared recorder has a provider (the `metrics` feature with
/// Prometheus enabled); otherwise the handles record none.
pub async fn prepare_database_handles(
    database: &crate::config::DatabaseConfig,
    metrics: aster_forge_metrics::SharedMetricsRecorder,
    instance: aster_forge_utils::id::RuntimeId,
) -> Result<PreparedDatabase> {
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

    let ready = {{crate_name}}_migration::run(db_handles.writer())
        .await
        .map_err(|error| crate::errors::AppError::Database(error.to_string()))?;
    // TODO(RFC-0001 phase 3): build the other Forge stores here once they are `ForgeStore`s.
    let audit = <aster_forge_audit::AuditLogStore as aster_forge_db::ForgeStore>::connect(&ready)
        .map_err(|error| crate::errors::AppError::Database(error.to_string()))?;
    let mail_outbox =
        <aster_forge_mail::MailOutboxStore as aster_forge_db::ForgeStore>::connect_with(
            &ready, instance,
        )
        .map_err(|error| crate::errors::AppError::Database(error.to_string()))?;

    db_handles.attach_reader().await?;
    Ok(PreparedDatabase {
        handles: db_handles,
        audit,
        mail_outbox,
    })
}
