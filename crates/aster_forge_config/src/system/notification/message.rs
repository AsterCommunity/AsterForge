use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use serde::{Deserialize, Serialize};
use std::future::Future;

use aster_forge_utils::json::JsonCodecError;

use crate::{ConfigCoreError, Result};

/// The most bytes a reload transport payload may carry when decoded. A longer payload is refused
/// before parsing, so a malformed or hostile broker message stays bounded; a valid message is far
/// smaller because its keys are the product registry's short config keys.
pub const MAX_RELOAD_MESSAGE_BYTES: usize = 1024 * 1024;

/// Notification payload published after configuration changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigReloadMessage {
    /// The product's reverse-DNS namespace, for example `com.astercosm.yggdrasil`. Decoding a
    /// payload validates it.
    pub namespace: ReverseDns,
    /// Runtime instance that emitted the message. Receivers ignore their own message: they
    /// applied the change before publishing it.
    pub origin_runtime_id: RuntimeId,
    /// Changed keys. Empty means receivers should reload all runtime config.
    pub keys: Vec<String>,
}

impl ConfigReloadMessage {
    /// Creates a reload message and sorts/deduplicates keys.
    #[must_use]
    pub fn new(
        namespace: ReverseDns,
        origin_runtime_id: RuntimeId,
        keys: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let mut keys = keys.into_iter().map(Into::into).collect::<Vec<_>>();
        keys.sort();
        keys.dedup();
        Self {
            namespace,
            origin_runtime_id,
            keys,
        }
    }

    /// Serializes the message for transport.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when the reload message cannot be
    /// serialized.
    pub fn encode(&self) -> Result<String> {
        serde_json::to_string(self)
            .map_err(|error| ConfigCoreError::Json(JsonCodecError::encode(error)))
    }

    /// Decodes a transport payload, refusing one longer than [`MAX_RELOAD_MESSAGE_BYTES`] before
    /// parsing it. The Redis subscription logs a decode error at WARN and skips the message, so an
    /// oversized or malformed message never stops the subscription or allocates its whole keys.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`](crate::ConfigCoreError) when the transport payload is longer
    /// than [`MAX_RELOAD_MESSAGE_BYTES`], malformed, or fails message validation.
    pub fn decode(payload: &str) -> Result<Self> {
        if payload.len() > MAX_RELOAD_MESSAGE_BYTES {
            return Err(ConfigCoreError::ReloadMessageTooLarge {
                max_bytes: MAX_RELOAD_MESSAGE_BYTES,
            });
        }
        serde_json::from_str(payload)
            .map_err(|error| ConfigCoreError::Json(JsonCodecError::decode(error)))
    }
}

/// Result of handling one reload notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigReloadDecision {
    /// The notification matched this process and triggered a reload.
    Reloaded,
    /// The notification belongs to another product namespace.
    IgnoredNamespace,
    /// The notification came from this process and should not be replayed.
    IgnoredOrigin,
}

impl ConfigReloadDecision {
    /// Returns the stable metrics label for this decision.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Reloaded => "reloaded",
            Self::IgnoredNamespace => "ignored_namespace",
            Self::IgnoredOrigin => "ignored_origin",
        }
    }
}

/// What a reload subscription filters on: the product's namespace and this process's runtime id.
/// Crate-private: the only reload path is `ConfigSyncRuntime::reload_subscription`, which adds
/// the check and the reconcile (#455).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigReloadWorkerConfig {
    /// The product's reverse-DNS namespace accepted by this worker.
    pub(crate) namespace: ReverseDns,
    /// Runtime instance of the current process.
    pub(crate) runtime_id: RuntimeId,
}

impl ConfigReloadWorkerConfig {
    /// Returns whether a message belongs to this worker namespace.
    fn accepts_namespace(&self, message: &ConfigReloadMessage) -> bool {
        message.namespace == self.namespace
    }

    /// Returns whether a message was emitted by this process.
    fn is_local_origin(&self, message: &ConfigReloadMessage) -> bool {
        message.origin_runtime_id == self.runtime_id
    }
}

/// Handles one reload notification by filtering namespace/origin and invoking `reload`.
///
/// # Errors
///
/// Returns [`ConfigCoreError`](crate::ConfigCoreError) when notification decoding or the selected
/// reload callback fails.
pub(crate) async fn handle_config_reload_notification<F, Fut>(
    config: &ConfigReloadWorkerConfig,
    message: ConfigReloadMessage,
    reload: F,
) -> Result<ConfigReloadDecision>
where
    F: FnOnce(ConfigReloadMessage) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    if !config.accepts_namespace(&message) {
        return Ok(ConfigReloadDecision::IgnoredNamespace);
    }
    if config.is_local_origin(&message) {
        return Ok(ConfigReloadDecision::IgnoredOrigin);
    }

    reload(message).await?;
    Ok(ConfigReloadDecision::Reloaded)
}
