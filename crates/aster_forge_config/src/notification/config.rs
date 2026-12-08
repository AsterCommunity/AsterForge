use aster_forge_utils::reverse_dns::ReverseDns;
use serde::{Deserialize, Serialize};
#[cfg(feature = "redis-pubsub")]
use std::sync::Arc;

use crate::{ConfigCoreError, ConfigSettingProblem, Result};

#[cfg(feature = "redis-pubsub")]
use super::notifier::RedisConfigChangeNotifier;
#[cfg(feature = "redis-pubsub")]
use super::notifier::SharedConfigChangeNotifier;
use super::runtime::ConfigSyncRuntime;

const fn invalid(field: &'static str, problem: ConfigSettingProblem) -> ConfigCoreError {
    ConfigCoreError::InvalidSetting { field, problem }
}

/// An endpoint the Redis backend needs is missing.
#[cfg(feature = "redis-pubsub")]
const ENDPOINT_REQUIRED: ConfigSettingProblem = ConfigSettingProblem::RequiredForBackend {
    backend: CONFIG_SYNC_BACKEND_REDIS,
};

/// `config_sync.backend = "redis"` in a build without the `redis-pubsub` feature.
#[cfg(not(feature = "redis-pubsub"))]
const REDIS_NOT_COMPILED: ConfigCoreError = invalid(
    "config_sync.backend",
    ConfigSettingProblem::FeatureNotCompiled {
        feature: "redis-pubsub",
    },
);

/// Disabled config-sync backend name.
pub const CONFIG_SYNC_BACKEND_DISABLED: &str = "disabled";
/// Redis pub/sub config-sync backend name.
pub const CONFIG_SYNC_BACKEND_REDIS: &str = "redis";

/// Config-sync broker endpoint input.
///
/// Either form is a normal configuration: a complete broker URL as one string, or a base URL
/// without userinfo plus raw credentials that the selected transport injects safely.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConfigSyncEndpoint {
    /// A complete broker URL.
    Url(String),
    /// A base broker URL without userinfo plus raw credentials.
    Credentials {
        /// Absolute broker URL without username or password.
        base_url: String,
        /// Raw broker username.
        #[serde(default, skip_serializing)]
        username: Option<String>,
        /// Raw broker password.
        #[serde(default, skip_serializing)]
        password: Option<String>,
    },
}

impl ConfigSyncEndpoint {
    /// Creates a complete-URL endpoint.
    pub fn url(url: impl Into<String>) -> Self {
        Self::Url(url.into())
    }

    /// Creates a base URL plus raw credentials endpoint.
    pub fn credentials(
        base_url: impl Into<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        Self::Credentials {
            base_url: base_url.into(),
            username,
            password,
        }
    }
}

impl Default for ConfigSyncEndpoint {
    fn default() -> Self {
        Self::Url(String::new())
    }
}

impl From<String> for ConfigSyncEndpoint {
    fn from(url: String) -> Self {
        Self::Url(url)
    }
}

impl From<&str> for ConfigSyncEndpoint {
    fn from(url: &str) -> Self {
        Self::Url(url.to_string())
    }
}

impl std::fmt::Debug for ConfigSyncEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url(_) => formatter.write_str("ConfigSyncEndpoint::Url(<redacted>)"),
            Self::Credentials { .. } => {
                formatter.write_str("ConfigSyncEndpoint::Credentials(<redacted>)")
            }
        }
    }
}

/// Static configuration for cross-process config reload synchronization.
///
/// The field names describe a generic broker contract instead of a Redis-only
/// shape. Current services can map `backend = "redis"` to Redis pub/sub, while
/// future `RabbitMQ`, NATS, or other transports can reuse the same product config
/// surface and add backend-specific interpretation behind the notifier factory.
///
/// There is no topic setting. The reload topic is `<namespace>.config_reload` for the product
/// namespace the runtime is built with, and the Redis channel is derived from it and the logical
/// database of [`Self::endpoint`] (`aster_forge_events::RedisEventBus::channel`): two
/// deployments that share a Redis server are kept apart by their database numbers, exactly as
/// their caches are. A configuration that still sets `topic`, from the file or from the
/// environment (such as `ASTER__CONFIG_SYNC__TOPIC`), is refused when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ConfigSyncConfigInput")]
pub struct ConfigSyncConfig {
    /// Transport backend name, for example `disabled` or `redis`.
    pub backend: String,
    /// Broker endpoint URL. Redis uses a Redis URL; its database number scopes the reload
    /// channel.
    pub endpoint: ConfigSyncEndpoint,
}

impl Default for ConfigSyncConfig {
    fn default() -> Self {
        Self {
            backend: Self::default_backend(),
            endpoint: ConfigSyncEndpoint::default(),
        }
    }
}

/// [`ConfigSyncConfig`] as read, with the removed `topic` key so a configuration that still sets
/// it is refused instead of silently ignored.
#[derive(Deserialize)]
struct ConfigSyncConfigInput {
    #[serde(default = "ConfigSyncConfig::default_backend")]
    backend: String,
    #[serde(default)]
    endpoint: ConfigSyncEndpoint,
    /// Whether the key is present, whatever its value (`null` included).
    #[serde(default, deserialize_with = "key_present")]
    topic: bool,
}

/// `true` for a present key, whatever its value: an `Option` would read `null` as absent.
fn key_present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

/// `[config_sync].topic` is set, from any source: the file, or a product's environment mapping
/// such as `ASTER__CONFIG_SYNC__TOPIC`. It was removed (#392).
///
/// TODO(1.0): refuses the removed key instead of ignoring it, for configurations written before
/// #392; remove when every product's deployed configurations dropped the key (#415 rewrites the
/// TOML file; an environment variable still refuses until then) (#399).
#[derive(Debug)]
pub(super) struct RemovedTopic;

impl std::fmt::Display for RemovedTopic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "remove [config_sync].topic from the configuration file and the environment (such \
             as ASTER__CONFIG_SYNC__TOPIC): the reload channel is derived from the product \
             namespace and the Redis database of config_sync.endpoint",
        )
    }
}

impl TryFrom<ConfigSyncConfigInput> for ConfigSyncConfig {
    type Error = RemovedTopic;

    fn try_from(input: ConfigSyncConfigInput) -> std::result::Result<Self, RemovedTopic> {
        if input.topic {
            return Err(RemovedTopic);
        }
        Ok(Self {
            backend: input.backend,
            endpoint: input.endpoint,
        })
    }
}

/// The reload topic of `namespace`: `<namespace>.config_reload`.
fn reload_topic(namespace: &ReverseDns) -> Result<ReverseDns> {
    namespace
        .join("config_reload")
        .map_err(ConfigCoreError::ReloadTopic)
}

impl ConfigSyncConfig {
    /// Returns the default disabled backend name.
    #[must_use]
    pub fn default_backend() -> String {
        CONFIG_SYNC_BACKEND_DISABLED.to_string()
    }

    /// Returns whether cross-process sync is enabled.
    #[must_use]
    pub fn enabled(&self) -> bool {
        !matches!(
            self.backend.trim().to_ascii_lowercase().as_str(),
            "" | "disabled" | "none"
        )
    }
}

impl crate::ValidatableConfig for ConfigSyncConfig {
    fn validate(&self) -> Result<()> {
        match self.backend.trim().to_ascii_lowercase().as_str() {
            "" | "disabled" | "none" => Ok(()),
            CONFIG_SYNC_BACKEND_REDIS => {
                #[cfg(not(feature = "redis-pubsub"))]
                return Err(REDIS_NOT_COMPILED);
                #[cfg(feature = "redis-pubsub")]
                match &self.endpoint {
                    ConfigSyncEndpoint::Url(endpoint) if endpoint.trim().is_empty() => {
                        Err(invalid("config_sync.endpoint", ENDPOINT_REQUIRED))
                    }
                    ConfigSyncEndpoint::Credentials { base_url, .. }
                        if base_url.trim().is_empty() =>
                    {
                        Err(invalid("config_sync.endpoint.base_url", ENDPOINT_REQUIRED))
                    }
                    _ => Ok(()),
                }
            }
            _ => Err(invalid(
                "config_sync.backend",
                ConfigSettingProblem::Unsupported,
            )),
        }
    }
}

/// Builds a namespaced config-sync runtime from static config.
///
/// This common backend factory owns backend dispatch, runtime ID generation, and the reload topic
/// (`<namespace>.config_reload`). Product crates only pass their reverse-DNS namespace and provide
/// their reload callback to [`ConfigSyncRuntime::run_reload_subscription`].
///
/// # Errors
///
/// As for [`build_config_sync_runtime_with_runtime_id`].
pub fn build_config_sync_runtime(
    config: &ConfigSyncConfig,
    namespace: ReverseDns,
) -> Result<ConfigSyncRuntime> {
    build_config_sync_runtime_with_runtime_id(
        config,
        namespace,
        aster_forge_utils::id::RuntimeId::generate().to_string(),
    )
}

/// Builds a namespaced config-sync runtime with an explicit runtime ID.
///
/// Products normally use [`build_config_sync_runtime`]. This variant is useful when the product
/// already has a stable process identity or when tests need deterministic self-origin filtering.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the sync backend, endpoint, credentials, or runtime id is
/// invalid, or [`ConfigCoreError::ReloadTopic`] when `<namespace>.config_reload` would be longer
/// than a reverse-DNS name may be (`namespace` over 114 bytes; a product asserts
/// `PRODUCT_NAMESPACE.join("config_reload")` in a test).
pub fn build_config_sync_runtime_with_runtime_id(
    config: &ConfigSyncConfig,
    namespace: ReverseDns,
    runtime_id: impl Into<String>,
) -> Result<ConfigSyncRuntime> {
    let runtime_id = runtime_id.into();
    match config.backend.trim().to_ascii_lowercase().as_str() {
        "" | "disabled" | "none" => Ok(ConfigSyncRuntime::disabled_with_runtime_id(
            namespace, runtime_id,
        )),
        CONFIG_SYNC_BACKEND_REDIS => {
            let topic = reload_topic(&namespace)?;
            build_redis_config_sync_runtime(config, namespace, runtime_id, topic)
        }
        _ => Err(invalid(
            "config_sync.backend",
            ConfigSettingProblem::Unsupported,
        )),
    }
}

#[cfg(feature = "redis-pubsub")]
fn build_redis_config_sync_runtime(
    config: &ConfigSyncConfig,
    namespace: ReverseDns,
    runtime_id: String,
    topic: ReverseDns,
) -> Result<ConfigSyncRuntime> {
    let notifier = match &config.endpoint {
        ConfigSyncEndpoint::Url(endpoint) => {
            if endpoint.trim().is_empty() {
                return Err(invalid("config_sync.endpoint", ENDPOINT_REQUIRED));
            }
            RedisConfigChangeNotifier::from_url(endpoint.trim(), topic)?
        }
        ConfigSyncEndpoint::Credentials {
            base_url,
            username,
            password,
        } => {
            if base_url.trim().is_empty() {
                return Err(invalid("config_sync.endpoint.base_url", ENDPOINT_REQUIRED));
            }
            RedisConfigChangeNotifier::from_credentials(
                base_url.trim(),
                username.as_deref(),
                password.as_deref(),
                topic,
            )?
        }
    };
    Ok(ConfigSyncRuntime::new(
        namespace,
        runtime_id,
        Arc::new(notifier) as SharedConfigChangeNotifier,
    ))
}

#[cfg(not(feature = "redis-pubsub"))]
fn build_redis_config_sync_runtime(
    _config: &ConfigSyncConfig,
    _namespace: ReverseDns,
    _runtime_id: String,
    _topic: ReverseDns,
) -> Result<ConfigSyncRuntime> {
    Err(REDIS_NOT_COMPILED)
}
