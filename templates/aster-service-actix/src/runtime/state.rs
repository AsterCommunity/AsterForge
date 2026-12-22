//! Product runtime state.
//!
//! Store product-owned resources here. Clone only cheap handles such as `Arc`, `web::Data`,
//! `DatabaseConnection`, `DbHandles`, and shared sender/metrics handles.

use std::sync::Arc;

use crate::config::AppConfig;
use crate::errors::Result;

/// Reads the cumulative log-sink counters from the guard `entrypoint::run` keeps alive.
pub type LoggingHealth = Arc<dyn Fn() -> aster_forge_logging::SinkHealth + Send + Sync>;

/// Shared runtime state passed to HTTP handlers and component factories.
#[derive(Clone)]
pub struct AppState {
    /// Static service configuration.
    pub config: Arc<AppConfig>,
    /// Database reader/writer handles.
    pub db_handles: aster_forge_db::DbHandles,
    /// Explicitly owned audit writer; its runtime component starts and joins the worker.
    pub audit_writer: Arc<aster_forge_audit::AuditWriter>,
    /// Shared cache backend.
    pub cache: Arc<dyn aster_forge_cache::CacheBackend>,
    /// Cross-process runtime config reload handle.
    pub config_sync: aster_forge_config::system::ConfigSyncRuntime,
    /// Shared metrics recorder.
    pub metrics: aster_forge_metrics::SharedMetricsRecorder,
    /// Product mail sender.
    pub mail_sender: Arc<dyn aster_forge_mail::MailSender>,
    /// The mail outbox dispatcher over the store built from the verified migrations; enqueue
    /// paths notify its `wakeup()` after their commit.
    pub mail_outbox:
        aster_forge_mail::MailOutboxConsumer<crate::services::mail_outbox_service::ProductMail>,
    /// Process-wide Prometheus scrape checker; every HTTP worker shares its password budget.
    pub metrics_auth:
        actix_web::web::Data<aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth>,
    /// Log-sink health from the process logging guard, when the entrypoint installed it.
    pub logging_health: Option<LoggingHealth>,
}

impl AppState {
    /// Creates runtime state from prepared resources.
    pub fn new(
        config: AppConfig,
        database: crate::db::runtime::PreparedDatabase,
        cache: Arc<dyn aster_forge_cache::CacheBackend>,
        config_sync: aster_forge_config::system::ConfigSyncRuntime,
        metrics: aster_forge_metrics::SharedMetricsRecorder,
        mail_sender: Arc<dyn aster_forge_mail::MailSender>,
        metrics_auth: actix_web::web::Data<
            aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth,
        >,
    ) -> Result<Self> {
        Ok(Self {
            config: Arc::new(config),
            audit_writer: Arc::new(aster_forge_audit::AuditWriter::new(database.audit)),
            db_handles: database.handles,
            mail_outbox: crate::services::mail_outbox_service::consumer(
                database.mail_outbox,
                mail_sender.clone(),
            )?,
            cache,
            config_sync,
            metrics,
            mail_sender,
            metrics_auth,
            logging_health: None,
        })
    }

    /// Returns the configured cache backend name.
    pub fn cache_backend_name(&self) -> &'static str {
        self.cache.backend_name()
    }

    /// Returns whether cross-process config reload notifications are enabled.
    pub fn config_sync_enabled(&self) -> bool {
        self.config_sync.enabled()
    }

    /// Returns the process's runtime instance id.
    pub fn runtime_id(&self) -> &aster_forge_utils::id::RuntimeId {
        self.config_sync.runtime_id()
    }
}
