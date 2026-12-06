//! Static configuration schema.
//!
//! Values in this module are loaded before the runtime component graph starts. These conservative
//! defaults keep the generated service runnable; `config.toml` can override any subset of them.

/// The service's database when the configuration names none.
pub const DEFAULT_DATABASE_URL: &str = "sqlite://{{project-name}}.db?mode=rwc";

/// Static service configuration used by the generated skeleton.
#[derive(
    Debug, Clone, serde::Deserialize, serde::Serialize, aster_forge_config::ValidateConfig,
)]
#[serde(default)]
pub struct AppConfig {
    /// HTTP server settings.
    pub server: ServerConfig,
    /// Database settings: Forge's section, validated by `aster_forge_config`'s `db` feature. A
    /// section without `url` gets [`DEFAULT_DATABASE_URL`] in the loader (resolved against the
    /// config directory, like an explicit `SQLite` path); startup resolves it into the
    /// `aster_forge_db::DatabaseConfig` it connects with.
    pub database: aster_forge_db::DatabaseConfigInput,
    /// Cache backend settings.
    pub cache: aster_forge_cache::CacheConfig,
    /// Cross-process runtime configuration reload settings.
    pub config_sync: aster_forge_config::ConfigSyncConfig,
    /// Logging settings: Forge's section, validated by `aster_forge_config`'s `logging` feature.
    /// The default logs text to the console; file outputs resolve relative paths against the
    /// config directory in the loader.
    pub logging: aster_forge_logging::LoggingConfig,
    /// Metrics exporters and the Prometheus scrape credential.
    pub observability: aster_forge_metrics::ObservabilityConfig,
}

impl aster_forge_config::ValidatableConfig for AppConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            database: aster_forge_db::DatabaseConfigInput {
                url: Some(DEFAULT_DATABASE_URL.into()),
                ..aster_forge_db::DatabaseConfigInput::default()
            },
            cache: aster_forge_cache::CacheConfig {
                backend: "memory".to_string(),
                endpoint: aster_forge_cache::CacheEndpoint::default(),
                default_ttl: 3600,
            },
            config_sync: aster_forge_config::ConfigSyncConfig {
                backend: "disabled".to_string(),
                endpoint: aster_forge_config::ConfigSyncEndpoint::default(),
                topic: "{{project-name}}.config_reload".to_string(),
            },
            logging: aster_forge_logging::LoggingConfig::default(),
            // Prometheus is opt-in, as in Aster products: an omitted section and an empty
            // `[observability]` table both leave the scrape route unmounted.
            observability: aster_forge_metrics::ObservabilityConfig::default(),
        }
    }
}

/// HTTP server settings.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct ServerConfig {
    /// HTTP bind host.
    pub host: String,
    /// HTTP bind port.
    pub port: u16,
    /// Actix worker count. `0` keeps Actix's default worker count.
    pub workers: usize,
    /// Temporary directory used by product-specific upload or processing paths.
    pub temp_dir: String,
}

impl aster_forge_config::ValidatableConfig for ServerConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        use aster_forge_config::{ConfigCoreError, ConfigSettingProblem};

        if self.host.trim().is_empty() {
            return Err(ConfigCoreError::InvalidSetting {
                field: "server.host",
                problem: ConfigSettingProblem::Empty,
            });
        }
        if self.port == 0 {
            return Err(ConfigCoreError::InvalidSetting {
                field: "server.port",
                problem: ConfigSettingProblem::Zero,
            });
        }
        Ok(())
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: {{server_port}},
            workers: 0,
            temp_dir: ".tmp".to_string(),
        }
    }
}
