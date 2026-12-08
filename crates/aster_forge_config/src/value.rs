//! Shared value metadata and API/storage value conversion.
//!
//! Aster services store runtime configuration as strings, with selected keys
//! presented as JSON arrays for list-like values. This module keeps that
//! conversion consistent while leaving product-specific validation and default
//! generation to registries owned by each service.

use serde::{Deserialize, Serialize};
use std::fmt;

use aster_forge_utils::json::JsonCodecError;

use crate::{ConfigCoreError, ConfigValueProblem, Result};
#[cfg(feature = "store")]
use sea_orm::entity::prelude::*;

/// Supported system configuration value types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[cfg_attr(feature = "store", derive(EnumIter, DeriveActiveEnum))]
#[cfg_attr(
    feature = "store",
    sea_orm(rs_type = "String", db_type = "String(StringLen::N(32))")
)]
#[serde(rename_all = "snake_case")]
pub enum ConfigValueType {
    /// A single-line string.
    #[cfg_attr(feature = "store", sea_orm(string_value = "string"))]
    String,
    /// A multi-line string.
    #[cfg_attr(feature = "store", sea_orm(string_value = "multiline"))]
    Multiline,
    /// A JSON array of strings.
    #[cfg_attr(feature = "store", sea_orm(string_value = "string_array"))]
    StringArray,
    /// One value selected from a known string enum.
    #[cfg_attr(feature = "store", sea_orm(string_value = "string_enum"))]
    StringEnum,
    /// A JSON array of values selected from a known string enum.
    #[cfg_attr(feature = "store", sea_orm(string_value = "string_enum_set"))]
    StringEnumSet,
    /// A numeric value stored as a string.
    #[cfg_attr(feature = "store", sea_orm(string_value = "number"))]
    Number,
    /// A boolean value stored as a string.
    #[cfg_attr(feature = "store", sea_orm(string_value = "boolean"))]
    Boolean,
}

impl ConfigValueType {
    /// Returns the canonical `snake_case` storage name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Multiline => "multiline",
            Self::StringArray => "string_array",
            Self::StringEnum => "string_enum",
            Self::StringEnumSet => "string_enum_set",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }

    /// Parses a canonical `snake_case` storage name.
    #[must_use]
    pub fn from_str_name(value: &str) -> Option<Self> {
        match value {
            "string" => Some(Self::String),
            "multiline" => Some(Self::Multiline),
            "string_array" => Some(Self::StringArray),
            "string_enum" => Some(Self::StringEnum),
            "string_enum_set" => Some(Self::StringEnumSet),
            "number" => Some(Self::Number),
            "boolean" => Some(Self::Boolean),
            _ => None,
        }
    }

    /// Returns whether this type stores a multi-line string.
    #[must_use]
    pub const fn is_multiline(self) -> bool {
        matches!(self, Self::Multiline)
    }

    /// Returns whether this type stores a JSON string array.
    #[must_use]
    pub const fn is_string_array(self) -> bool {
        matches!(self, Self::StringArray)
    }

    /// Returns whether this type stores a JSON string enum set.
    #[must_use]
    pub const fn is_string_enum_set(self) -> bool {
        matches!(self, Self::StringEnumSet)
    }

    /// Returns whether this type stores list-like strings.
    #[must_use]
    pub const fn is_string_list(self) -> bool {
        matches!(self, Self::StringArray | Self::StringEnumSet)
    }
}

impl fmt::Display for ConfigValueType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Origin of a stored configuration value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[cfg_attr(feature = "store", derive(EnumIter, DeriveActiveEnum))]
#[cfg_attr(
    feature = "store",
    sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")
)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    /// Value is defined by the product registry.
    #[default]
    #[cfg_attr(feature = "store", sea_orm(string_value = "system"))]
    System,
    /// Value is user-defined and not backed by a product registry entry.
    #[cfg_attr(feature = "store", sea_orm(string_value = "custom"))]
    Custom,
}

impl ConfigSource {
    /// Returns the canonical `snake_case` storage name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Custom => "custom",
        }
    }

    /// Parses a canonical `snake_case` storage name.
    #[must_use]
    pub fn from_str_name(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Self::System),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

impl fmt::Display for ConfigSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Consumer visibility for a stored configuration value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[cfg_attr(feature = "store", derive(EnumIter, DeriveActiveEnum))]
#[cfg_attr(
    feature = "store",
    sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")
)]
#[serde(rename_all = "snake_case")]
pub enum ConfigVisibility {
    /// Only backend code and privileged APIs may see the value.
    #[default]
    #[cfg_attr(feature = "store", sea_orm(string_value = "private"))]
    Private,
    /// Anonymous clients may see the value.
    #[cfg_attr(feature = "store", sea_orm(string_value = "public"))]
    Public,
    /// Authenticated clients may see the value.
    #[cfg_attr(feature = "store", sea_orm(string_value = "authenticated"))]
    Authenticated,
}

impl ConfigVisibility {
    /// Returns the canonical `snake_case` storage name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Public => "public",
            Self::Authenticated => "authenticated",
        }
    }

    /// Parses a canonical `snake_case` storage name.
    #[must_use]
    pub fn from_str_name(value: &str) -> Option<Self> {
        match value {
            "private" => Some(Self::Private),
            "public" => Some(Self::Public),
            "authenticated" => Some(Self::Authenticated),
            _ => None,
        }
    }

    /// Returns whether anonymous clients may see this value.
    #[must_use]
    pub const fn visible_to_public(self) -> bool {
        matches!(self, Self::Public)
    }

    /// Returns whether authenticated clients may see this value.
    #[must_use]
    pub const fn visible_to_authenticated(self) -> bool {
        matches!(self, Self::Public | Self::Authenticated)
    }
}

impl fmt::Display for ConfigVisibility {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// API-facing configuration value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub enum ConfigValue {
    /// Scalar string value.
    String(String),
    /// JSON string-list value.
    StringArray(Vec<String>),
}

impl ConfigValue {
    /// Redacted value used when presenting sensitive configuration through APIs or audit logs.
    pub const REDACTED: &'static str = "***REDACTED***";

    /// Converts a storage string into an API-facing value for `value_type`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the stored string does not match the declared value type.
    /// Like [`parse_string_array_config_value`], the error names the value type and the shape
    /// problem but never quotes the stored value.
    pub fn from_storage(value_type: impl Into<ConfigValueType>, value: String) -> Result<Self> {
        let value_type = value_type.into();
        if !value_type.is_string_list() {
            return Ok(Self::String(value));
        }

        string_array(&value)
            .map(Self::StringArray)
            .map_err(|problem| ConfigCoreError::InvalidStorageValue {
                value_type,
                problem,
            })
    }

    /// Converts a storage string into an API-facing value and falls back to an empty value on
    /// malformed stored data.
    ///
    /// Products should still validate writes strictly. This helper is for read/presentation paths
    /// where a single bad database row should not break the entire admin config page.
    pub fn from_storage_lossy(
        value_type: impl Into<ConfigValueType>,
        value: String,
        on_invalid: impl FnOnce(&ConfigCoreError),
    ) -> Self {
        let value_type = value_type.into();
        match Self::from_storage(value_type, value) {
            Ok(value) => value,
            Err(error) => {
                on_invalid(&error);
                Self::empty_for_type(value_type)
            }
        }
    }

    /// Returns the canonical redacted API value.
    #[must_use]
    pub fn redacted() -> Self {
        Self::String(Self::REDACTED.to_string())
    }

    /// Returns the empty API value appropriate for a declared value type.
    pub fn empty_for_type(value_type: impl Into<ConfigValueType>) -> Self {
        if value_type.into().is_string_list() {
            Self::StringArray(Vec::new())
        } else {
            Self::String(String::new())
        }
    }

    /// Returns whether this value is logically empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::String(value) => value.trim().is_empty(),
            Self::StringArray(values) => values.is_empty(),
        }
    }

    /// Converts an API-facing value into a storage string for `value_type`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the typed value does not match the requested storage type.
    pub fn to_storage_for_type(&self, value_type: impl Into<ConfigValueType>) -> Result<String> {
        let value_type = value_type.into();
        match (value_type, self) {
            (
                ConfigValueType::StringArray | ConfigValueType::StringEnumSet,
                Self::StringArray(values),
            ) => serde_json::to_string(values)
                .map_err(|error| ConfigCoreError::Json(JsonCodecError::encode(error))),
            (ConfigValueType::StringArray | ConfigValueType::StringEnumSet, Self::String(_)) => {
                Err(ConfigCoreError::InvalidStorageValue {
                    value_type,
                    problem: ConfigValueProblem::NotStringArray { found: "string" },
                })
            }
            (_, Self::String(value)) => Ok(value.clone()),
            (_, Self::StringArray(_)) => Err(ConfigCoreError::InvalidStorageValue {
                value_type,
                problem: ConfigValueProblem::ArrayNotSupported,
            }),
        }
    }

    /// Converts the value into an audit-friendly string.
    #[must_use]
    pub fn to_audit_string(&self) -> String {
        match self {
            Self::String(value) => value.clone(),
            Self::StringArray(values) => serde_json::to_string(values)
                .unwrap_or_else(|_| "<invalid string list value>".to_string()),
        }
    }
}

impl From<&str> for ConfigValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<&String> for ConfigValue {
    fn from(value: &String) -> Self {
        Self::String(value.clone())
    }
}

impl From<String> for ConfigValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<Vec<String>> for ConfigValue {
    fn from(value: Vec<String>) -> Self {
        Self::StringArray(value)
    }
}

/// Builds a configuration value for API presentation.
///
/// Sensitive values are redacted and malformed historical storage values fall back to an empty
/// value for the declared type. Products should use this in API read/list paths instead of
/// repeating redaction and lossy parsing logic in each service.
pub fn present_config_value(
    value_type: impl Into<ConfigValueType>,
    value: String,
    is_sensitive: bool,
    on_invalid: impl FnOnce(&ConfigCoreError),
) -> ConfigValue {
    if is_sensitive {
        ConfigValue::redacted()
    } else {
        ConfigValue::from_storage_lossy(value_type, value, on_invalid)
    }
}

/// Builds an audit-safe string from a stored configuration value.
///
/// Sensitive values are always represented by [`ConfigValue::REDACTED`]. Non-sensitive values use
/// the same lossy read path as API presentation so audit recording does not fail because of one
/// malformed historical row.
pub fn config_value_audit_string(
    value_type: impl Into<ConfigValueType>,
    value: String,
    is_sensitive: bool,
    on_invalid: impl FnOnce(&ConfigCoreError),
) -> String {
    if is_sensitive {
        ConfigValue::REDACTED.to_string()
    } else {
        ConfigValue::from_storage_lossy(value_type, value, on_invalid).to_audit_string()
    }
}

/// Validates a storage string against a declared value type.
///
/// This performs only product-neutral structural checks. Domain-specific rules,
/// such as enum membership or cross-field constraints, belong to registry
/// normalizers and dependency validators.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the stored value violates its declared type contract.
pub fn validate_storage_value(value_type: ConfigValueType, value: &str) -> Result<()> {
    let trimmed = value.trim();
    let problem = match value_type {
        ConfigValueType::Boolean => {
            (trimmed != "true" && trimmed != "false").then_some(ConfigValueProblem::NotBoolean)
        }
        // f64 parsing accepts NaN/inf literals; storing them would propagate
        // non-finite values into every reader's arithmetic.
        ConfigValueType::Number => (!trimmed.parse::<f64>().is_ok_and(f64::is_finite))
            .then_some(ConfigValueProblem::NotFiniteNumber),
        ConfigValueType::StringArray | ConfigValueType::StringEnumSet => {
            string_array(trimmed).err()
        }
        ConfigValueType::String | ConfigValueType::StringEnum | ConfigValueType::Multiline => None,
    };
    problem.map_or(Ok(()), |problem| {
        Err(ConfigCoreError::InvalidStorageValue {
            value_type,
            problem,
        })
    })
}

/// Parses a JSON array of strings stored in a configuration value.
///
/// Product crates can use this before applying domain-specific normalization
/// such as URL canonicalization, domain lower-casing, allow-list filtering, or
/// duplicate removal. The `key` is only used to produce a precise validation
/// error.
///
/// # Errors
///
/// Returns [`ConfigCoreError::InvalidValue`] when the stored value is not a JSON array of
/// strings. The problem names the shape (invalid JSON with its position, the JSON type found
/// instead of an array, or the index and type of the first non-string element) and never quotes
/// the value: configuration values such as email allowlists are personal data, and error text
/// reaches logs.
pub fn parse_string_array_config_value(value: &str, key: &str) -> Result<Vec<String>> {
    string_array(value).map_err(|problem| ConfigCoreError::invalid_value_of(key, problem))
}

/// Parses a JSON array of strings, or says why `value` is not one without quoting any part of it.
///
/// `serde_json` error messages embed fragments of the input (an unexpected string is quoted), so
/// the problem is rebuilt from structure alone.
fn string_array(value: &str) -> std::result::Result<Vec<String>, ConfigValueProblem> {
    let value = value.trim();
    serde_json::from_str::<Vec<String>>(value).map_err(|_| {
        match serde_json::from_str::<serde_json::Value>(value) {
            Err(error) => ConfigValueProblem::InvalidJson {
                line: error.line(),
                column: error.column(),
            },
            // An array the typed parse refused has a non-string item.
            Ok(serde_json::Value::Array(items)) => {
                let (index, item) = items
                    .iter()
                    .enumerate()
                    .find(|(_, item)| !item.is_string())
                    .unwrap_or((0, &serde_json::Value::Null));
                ConfigValueProblem::NonStringItem {
                    index,
                    found: json_type_name(item),
                }
            }
            Ok(other) => ConfigValueProblem::NotStringArray {
                found: json_type_name(&other),
            },
        }
    })
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Parses a single string enum value with legacy single-item array compatibility.
///
/// New `string_enum` config values should be stored as scalar strings. Some older Aster
/// deployments stored single-select values as a JSON array with exactly one string because the UI
/// previously treated them like enum sets. This helper keeps that migration-compatible shape in one
/// place while product crates still own the concrete enum and accepted values.
///
/// TODO(1.0): the single-item array form is accepted only for values older deployments stored;
/// remove when every product has rewritten its stored single-select values to scalar strings
/// (#399).
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when selection count or a selected value is invalid.
pub fn parse_single_string_enum_selection<T>(
    value: &str,
    key: &str,
    allowed_values: &'static str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<T> {
    let trimmed = value.trim();
    let selected = if trimmed.starts_with('[') {
        let items = parse_string_array_config_value(trimmed, key)?;
        let [item] = items.as_slice() else {
            return Err(ConfigCoreError::invalid_value_of(
                key,
                ConfigValueProblem::NotExactlyOne,
            ));
        };
        item.clone()
    } else {
        trimmed.to_string()
    };

    parse(&selected).ok_or_else(|| {
        ConfigCoreError::invalid_value_of(
            key,
            ConfigValueProblem::NotAllowed {
                allowed: allowed_values,
            },
        )
    })
}

/// Parses a string enum set from a JSON array of strings.
///
/// Product crates still own the concrete enum, canonical names, allowed values,
/// and default set. Forge only handles the shared storage shape and duplicate
/// detection so every service reports consistent malformed enum-set config.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the enum set is malformed, duplicated, or unknown.
pub fn parse_string_enum_set_selection<T>(
    value: &str,
    key: &str,
    item_name: &'static str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Vec<T>>
where
    T: Copy + Eq,
{
    let values = parse_string_array_config_value(value, key)?;
    let mut selected = Vec::with_capacity(values.len());

    for (index, raw) in values.iter().enumerate() {
        let Some(item) = parse(raw) else {
            return Err(ConfigCoreError::invalid_value_of(
                key,
                ConfigValueProblem::UnknownItem {
                    item: item_name,
                    index,
                },
            ));
        };
        if selected.contains(&item) {
            return Err(ConfigCoreError::invalid_value_of(
                key,
                ConfigValueProblem::DuplicateItem {
                    item: item_name,
                    index,
                },
            ));
        }
        selected.push(item);
    }

    Ok(selected)
}

/// Parses and normalizes a string enum set into authoritative order.
///
/// This is useful for `string_enum_set` config values whose storage order should
/// stay stable regardless of the order provided by an API request. The returned
/// values are the canonical storage strings from `display`.
///
/// # Errors
///
/// Returns [`ConfigCoreError`] when the selected enum set cannot be normalized.
pub fn normalize_string_enum_set_selection<T>(
    value: &str,
    key: &str,
    item_name: &'static str,
    authoritative_order: &[T],
    parse: impl Fn(&str) -> Option<T>,
    display: impl Fn(T) -> &'static str,
) -> Result<Vec<&'static str>>
where
    T: Copy + Eq,
{
    let selected = parse_string_enum_set_selection(value, key, item_name, parse)?;
    Ok(authoritative_order
        .iter()
        .copied()
        .filter(|item| selected.contains(item))
        .map(display)
        .collect())
}

#[cfg(test)]
mod tests;
