//! The rows the store inserts: a registered setting's, a seed's and a custom key's.

use chrono::{DateTime, Utc};
use sea_orm::Set;

use super::entity::ActiveModel;
use crate::system::registry::ConfigSeedRecord;
use crate::system::{
    ConfigDefinition, ConfigSensitivity, ConfigSource, ConfigValueType, ConfigVisibility,
};

/// A registered setting's row, dated `now` (a placeholder an insert's stamp replaces).
pub(super) fn system_row(
    definition: &ConfigDefinition,
    value: String,
    now: DateTime<Utc>,
    updated_by: Option<i64>,
) -> ActiveModel {
    ActiveModel {
        key: Set(definition.key().to_owned()),
        value: Set(value),
        value_type: Set(definition.value_type()),
        requires_restart: Set(definition.requires_restart()),
        is_sensitive: Set(definition.is_sensitive()),
        source: Set(ConfigSource::System),
        visibility: Set(definition.visibility()),
        namespace: Set(String::new()),
        category: Set(definition.category().to_owned()),
        description: Set(definition.description().to_owned()),
        updated_at: Set(now),
        updated_by: Set(updated_by),
        ..Default::default()
    }
}

/// A seed's row, dated at the epoch until it is stamped after its insert.
pub(super) fn seed_row(seed: ConfigSeedRecord) -> ActiveModel {
    ActiveModel {
        key: Set(seed.key),
        value: Set(seed.value),
        value_type: Set(seed.value_type),
        requires_restart: Set(seed.requires_restart),
        is_sensitive: Set(seed.is_sensitive),
        source: Set(seed.source),
        visibility: Set(seed.visibility),
        namespace: Set(String::new()),
        category: Set(seed.category),
        description: Set(seed.description),
        updated_at: Set(DateTime::UNIX_EPOCH),
        updated_by: Set(None),
        ..Default::default()
    }
}

/// A custom key's row, dated `now`.
pub(super) fn custom_row(
    key: &str,
    value: String,
    visibility: ConfigVisibility,
    sensitivity: ConfigSensitivity,
    now: DateTime<Utc>,
    updated_by: Option<i64>,
) -> ActiveModel {
    ActiveModel {
        key: Set(key.to_owned()),
        value: Set(value),
        value_type: Set(ConfigValueType::String),
        requires_restart: Set(false),
        is_sensitive: Set(sensitivity == ConfigSensitivity::Sensitive),
        source: Set(ConfigSource::Custom),
        visibility: Set(visibility),
        namespace: Set(String::new()),
        category: Set(String::new()),
        description: Set(String::new()),
        updated_at: Set(now),
        updated_by: Set(updated_by),
        ..Default::default()
    }
}
