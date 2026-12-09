//! The `SeaORM` entity of `aster_forge_system_config`: current state, crate-private. Products use
//! [`super::SystemConfigStore`] and [`crate::system::SystemConfigEntry`]; the migration entries carry the
//! frozen DDL.

use sea_orm::entity::prelude::*;

use crate::system::{ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry};

/// `SeaORM` model for `aster_forge_system_config`.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_system_config")]
pub(crate) struct Model {
    /// Stable row id.
    #[sea_orm(primary_key)]
    pub(crate) id: i64,
    /// Stable configuration key.
    #[sea_orm(unique, column_type = "String(StringLen::N(128))")]
    pub(crate) key: String,
    /// Storage value. List-like values are JSON strings.
    #[sea_orm(column_type = "Text")]
    pub(crate) value: String,
    /// Storage value type.
    #[sea_orm(column_type = "String(StringLen::N(32))", default_value = "string")]
    pub(crate) value_type: ConfigValueType,
    /// Whether changes require process restart to take effect.
    #[sea_orm(default_value = false)]
    pub(crate) requires_restart: bool,
    /// Whether APIs and audit logs should redact this value.
    #[sea_orm(default_value = false)]
    pub(crate) is_sensitive: bool,
    /// System-defined or custom user-defined source.
    #[sea_orm(column_type = "String(StringLen::N(16))", default_value = "system")]
    pub(crate) source: ConfigSource,
    /// Consumer visibility.
    #[sea_orm(column_type = "String(StringLen::N(16))", default_value = "private")]
    pub(crate) visibility: ConfigVisibility,
    /// Optional product namespace. Existing Aster services use an empty namespace.
    #[sea_orm(column_type = "String(StringLen::N(64))", default_value = "")]
    pub(crate) namespace: String,
    /// Product category for UI grouping.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub(crate) category: String,
    /// Product description for admin UIs.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    pub(crate) description: String,
    /// Last update timestamp.
    pub(crate) updated_at: DateTimeUtc,
    /// Optional actor user id.
    pub(crate) updated_by: Option<i64>,
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub(crate) enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

impl Model {
    /// The row as the public record.
    pub(crate) fn into_entry(self) -> SystemConfigEntry {
        SystemConfigEntry {
            id: self.id,
            key: self.key,
            value: self.value,
            value_type: self.value_type,
            requires_restart: self.requires_restart,
            is_sensitive: self.is_sensitive,
            source: self.source,
            visibility: self.visibility,
            category: self.category,
            description: self.description,
            namespace: self.namespace,
            updated_at: self.updated_at,
            updated_by: self.updated_by,
        }
    }
}
