//! Error type shared by the configuration core.
//!
//! Product services map these errors into their own public API error codes at
//! the boundary. The core deliberately keeps variants small and transport
//! neutral so it can be reused by HTTP services, CLI tools, workers, and tests.

use crate::ValidatableConfig;

/// Result type returned by configuration-core operations.
pub type Result<T> = std::result::Result<T, ConfigCoreError>;

/// Error returned by configuration-core helpers.
#[derive(Debug, thiserror::Error)]
pub enum ConfigCoreError {
    /// A value failed semantic validation.
    #[error("{0}")]
    InvalidValue(String),
    /// A requested key was not present in the registry.
    #[error("unknown config key '{0}'")]
    UnknownKey(String),
    /// A storage backend operation failed.
    #[error("config store operation failed: {0}")]
    Store(String),
    /// A reload notification could not be published or received. The source says which
    /// transport failed and why.
    #[error("config notification failed")]
    Notification(#[source] ConfigNotificationError),
    /// JSON serialization or deserialization failed.
    #[error("config JSON operation failed: {0}")]
    Json(#[from] serde_json::Error),
}

impl ConfigCoreError {
    /// Creates an invalid-value error.
    pub fn invalid_value(message: impl Into<String>) -> Self {
        Self::InvalidValue(message.into())
    }

    /// Creates a storage-backend error.
    pub fn store(message: impl Into<String>) -> Self {
        Self::Store(message.into())
    }
}

/// Why a reload notification could not be published or received: the transport's own error,
/// passed through unchanged. Neither variant's text shows a URL, a credential or Redis's reply.
#[derive(Debug, thiserror::Error)]
pub enum ConfigNotificationError {
    /// The in-memory notifier's channel closed, or the subscriber fell behind and missed
    /// notifications.
    #[error(transparent)]
    Channel(tokio::sync::broadcast::error::RecvError),
    /// The Redis Pub/Sub transport failed. A Redis driver failure inside it says whether Redis
    /// was unreachable
    /// ([`RedisDriverError::is_unavailable`](aster_forge_redis::RedisDriverError::is_unavailable)).
    #[cfg(feature = "redis-pubsub")]
    #[error(transparent)]
    Redis(aster_forge_events::RedisEventBusError),
}

impl From<ConfigNotificationError> for ConfigCoreError {
    fn from(error: ConfigNotificationError) -> Self {
        Self::Notification(error)
    }
}

impl<T: ValidatableConfig> ValidatableConfig for Option<T> {
    fn validate(&self) -> Result<()> {
        if let Some(value) = self {
            value.validate()
        } else {
            Ok(())
        }
    }
}

impl<T: ValidatableConfig> ValidatableConfig for Vec<T> {
    fn validate(&self) -> Result<()> {
        for value in self {
            value.validate()?;
        }
        Ok(())
    }
}

macro_rules! impl_noop_validation {
    ($($type:ty),+ $(,)?) => {
        $(
            impl ValidatableConfig for $type {
                fn validate(&self) -> Result<()> {
                    Ok(())
                }
            }
        )+
    };
}

impl_noop_validation!(
    String, bool, u8, u16, u32, u64, usize, i8, i16, i32, i64, isize, f32, f64
);
