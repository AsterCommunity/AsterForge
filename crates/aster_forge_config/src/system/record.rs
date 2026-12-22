//! The system configuration record and its API presentation.

use chrono::{DateTime, Utc};

use crate::{
    ConfigCoreError,
    system::{ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility},
};

use super::value::{ConfigSensitivity, present_config_value};

/// One stored system configuration row: what `SystemConfigStore` (feature `store`) reads and
/// writes, what the runtime caches hold, and what admin APIs present. Products build it directly
/// in test fixtures; it is not the table's entity.
#[derive(Clone, PartialEq, Eq)]
pub struct SystemConfigEntry {
    /// Stable row id.
    pub id: i64,
    /// Stable storage key.
    pub key: String,
    /// Storage string.
    pub value: String,
    /// Storage and API value kind.
    pub value_type: ConfigValueType,
    /// Whether a running process should ignore hot updates after first load.
    pub requires_restart: bool,
    /// Whether the value must be redacted in API and audit output.
    pub is_sensitive: bool,
    /// Source of this value.
    pub source: ConfigSource,
    /// Consumer visibility.
    pub visibility: ConfigVisibility,
    /// Product-defined category.
    pub category: String,
    /// Backend-facing description.
    pub description: String,
    /// Optional product namespace. Existing Aster services use an empty namespace.
    pub namespace: String,
    /// Last update time.
    pub updated_at: DateTime<Utc>,
    /// The actor that last updated the row, when known.
    pub updated_by: Option<i64>,
}

/// API-facing representation of a stored system configuration row.
///
/// This keeps the product-neutral field mapping, sensitive-value redaction, and lossy historical
/// value parsing in Forge while leaving product API envelopes, permissions, warning calculation,
/// and `OpenAPI` schema ownership in each service.
#[derive(Clone, Debug, PartialEq)]
pub struct PresentedSystemConfig {
    /// Stable row id.
    pub id: i64,
    /// Stable configuration key.
    pub key: String,
    /// API-facing value with sensitive rows redacted.
    pub value: ConfigValue,
    /// Storage value type.
    pub value_type: ConfigValueType,
    /// Whether changes require process restart to take effect.
    pub requires_restart: bool,
    /// Whether APIs and audit logs should redact this value.
    pub is_sensitive: bool,
    /// System-defined or custom user-defined source.
    pub source: ConfigSource,
    /// Consumer visibility.
    pub visibility: ConfigVisibility,
    /// Optional product namespace.
    pub namespace: String,
    /// Product category for UI grouping.
    pub category: String,
    /// Product description for admin UIs.
    pub description: String,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
    /// Optional actor user id.
    pub updated_by: Option<i64>,
}

impl std::fmt::Debug for SystemConfigEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A settings type that holds a secret writes its `Debug` by hand (R4): a sensitive row
        // holds its value in plain text unless it is sealed, so it is never printed.
        let value = if self.is_sensitive {
            "<redacted>"
        } else {
            self.value.as_str()
        };
        formatter
            .debug_struct("SystemConfigEntry")
            .field("id", &self.id)
            .field("key", &self.key)
            .field("value", &value)
            .field("value_type", &self.value_type)
            .field("requires_restart", &self.requires_restart)
            .field("is_sensitive", &self.is_sensitive)
            .field("source", &self.source)
            .field("visibility", &self.visibility)
            .field("category", &self.category)
            .field("description", &self.description)
            .field("namespace", &self.namespace)
            .field("updated_at", &self.updated_at)
            .field("updated_by", &self.updated_by)
            .finish()
    }
}

impl SystemConfigEntry {
    /// The row's `is_sensitive` column as a [`ConfigSensitivity`], for
    /// [`config_value_audit_string`](crate::system::config_value_audit_string).
    #[must_use]
    pub const fn sensitivity(&self) -> ConfigSensitivity {
        if self.is_sensitive {
            ConfigSensitivity::Sensitive
        } else {
            ConfigSensitivity::NotSensitive
        }
    }

    /// The row as an API presents it: the value parsed (lossily for historical values, reporting
    /// them to `on_invalid`) and redacted when sensitive.
    #[must_use]
    pub fn present(self, on_invalid: impl FnOnce(&ConfigCoreError)) -> PresentedSystemConfig {
        let sensitivity = self.sensitivity();
        let value = present_config_value(self.value_type, self.value, sensitivity, on_invalid);
        PresentedSystemConfig {
            id: self.id,
            key: self.key,
            value,
            value_type: self.value_type,
            requires_restart: self.requires_restart,
            is_sensitive: self.is_sensitive,
            source: self.source,
            visibility: self.visibility,
            namespace: self.namespace,
            category: self.category,
            description: self.description,
            updated_at: self.updated_at,
            updated_by: self.updated_by,
        }
    }
}
