//! Database runtime component registration.

use crate::errors::Result;

const DATABASE_SHUTDOWN_DEPENDENCIES: &[&str] = &[
    aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
    aster_forge_mail::MAIL_OUTBOX_COMPONENT,
    aster_forge_audit::AUDIT_COMPONENT,
];

/// Creates the database runtime component used by the product entrypoint: the handles close
/// after the task groups, the mail outbox drain and the audit writer drain.
pub fn database_component(
    db_handles: aster_forge_db::DbHandles,
) -> aster_forge_runtime::DatabaseRuntimeComponent {
    aster_forge_runtime::DatabaseRuntimeComponent::new(db_handles, DATABASE_SHUTDOWN_DEPENDENCIES)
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

/// Writes the full diagnostic of failed startup migrations for the operator:
/// [`aster_forge_db_migration::ForgeMigrationsError::operator_detail`], which names the failed
/// statement's error or a refused legacy import. Write it to stderr or the startup log only, never
/// to a response: it may contain SQL fragments, values and connection details.
pub fn report_migration_failure(
    error: &aster_forge_db_migration::ForgeMigrationsError,
    out: &mut impl std::io::Write,
) {
    // Nothing else can report a failed write to stderr; startup fails with the error either way.
    let _ = writeln!(
        out,
        "startup migrations failed: {}",
        error.operator_detail()
    );
}

/// Connects the writer, runs the migrations on it, attaches the reader, then builds the Forge
/// stores from the verified result (the audit store keeps the handles its writer connects
/// from). `instance` is the process's runtime id; `clock` is the process's one clock, which the
/// stores read.
///
/// DB metrics are recorded when the shared recorder has a provider (the `metrics` feature with
/// Prometheus enabled); otherwise the handles record none.
pub async fn prepare_database_handles(
    database: &aster_forge_db::DatabaseConfig,
    metrics: aster_forge_metrics::SharedMetricsRecorder,
    instance: aster_forge_utils::id::RuntimeId,
    clock: aster_forge_db::clock::Clock,
) -> Result<PreparedDatabase> {
    let mut open = database.opener();
    if let Some(provider) = metrics.provider() {
        let db_metrics = aster_forge_metrics::DbClientMetrics::new(&provider)
            .map_err(|error| crate::errors::AppError::Config(error.to_string()))?;
        open = open.metrics(std::sync::Arc::new(db_metrics));
    }
    let writer = open.open().await?;

    let ready = match {{crate_name}}_migration::run(writer.writer(), clock).await {
        Ok(ready) => ready,
        Err(error) => {
            // The operator needs the migration's own message to act; it goes to stderr only.
            // The returned error keeps its redacted text and ends the process non-zero.
            report_migration_failure(&error, &mut std::io::stderr());
            // Startup stops here: close the writer's pool rather than drop it open.
            let _closed = writer.close().await;
            return Err(crate::errors::AppError::Database(crate::errors::chain(
                &error,
            )));
        }
    };
    let db_handles = writer.attach_reader().await?;
    // TODO(RFC-0001 phase 3): build the other Forge stores here once they are `ForgeStore`s.
    // The audit writer opens its own connection from the handles the store is connected with.
    let audit = <aster_forge_audit::AuditLogStore as aster_forge_db::schema::ForgeStore>::connect(
        &ready,
        db_handles.clone(),
    )
    .map_err(|error| crate::errors::AppError::Database(error.to_string()))?;
    let mail_outbox =
        <aster_forge_mail::MailOutboxStore as aster_forge_db::schema::ForgeStore>::connect(
            &ready, instance,
        )
        .map_err(|error| crate::errors::AppError::Database(error.to_string()))?;

    Ok(PreparedDatabase {
        handles: db_handles,
        audit,
        mail_outbox,
    })
}
