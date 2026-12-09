//! What the store writes (#522): a value only the registry makes, so every write of a registered
//! setting has passed its write check and every custom write has a key the registry does not
//! declare.

use std::fmt;

use crate::system::ConfigDefinition;

/// A value of a registered setting that passed the registry's write check
/// ([`ConfigRegistry::normalize_value`](crate::system::ConfigRegistry::normalize_value)): the
/// definition it was checked against and its stored text, which the setting's type reads back.
/// Only the registry makes one, so a registered setting cannot be stored without its check:
///
/// ```compile_fail,E0451
/// // No constructor outside the registry: an unchecked value of a registered key does not
/// // compile.
/// let value = aster_forge_config::system::CheckedValue {
///     definition: todo!(),
///     stored: "yes".into(),
/// };
/// ```
///
/// The store writes it only when that definition is the one its own registry holds for the key
/// (the same `static` item), so a value another registry checked under the same key is refused.
/// Equality compares the definition by identity and the text. `Debug` shows the key only: the
/// value can be a secret.
#[derive(Clone)]
pub struct CheckedValue {
    definition: &'static ConfigDefinition,
    stored: String,
}

impl CheckedValue {
    pub(crate) const fn new(definition: &'static ConfigDefinition, stored: String) -> Self {
        Self { definition, stored }
    }

    /// The registered key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.definition.key()
    }

    /// Whether this value was checked against `definition` itself (the same item, not an equal
    /// one). The store's check (feature `store`).
    #[cfg(feature = "store")]
    pub(crate) fn checked_against(&self, definition: &ConfigDefinition) -> bool {
        std::ptr::eq(self.definition, definition)
    }

    /// The stored text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.stored
    }

    pub(crate) fn into_stored(self) -> String {
        self.stored
    }
}

impl PartialEq for CheckedValue {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.definition, other.definition) && self.stored == other.stored
    }
}

impl Eq for CheckedValue {}

impl fmt::Debug for CheckedValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CheckedValue")
            .field("key", &self.key())
            .finish_non_exhaustive()
    }
}

/// A value of a custom key: one the registry does not declare, stored as a scalar string. Only
/// the registry makes one ([`ConfigRegistry::custom_value`](crate::system::ConfigRegistry::custom_value)),
/// and it refuses a registered key, so a registered setting never reaches the store this way.
/// The product owns a custom key's other rules.
///
/// `Debug` shows the key only: the value can be a secret.
#[derive(Clone, PartialEq, Eq)]
pub struct CustomValue {
    key: String,
    stored: String,
}

impl CustomValue {
    pub(crate) const fn new(key: String, stored: String) -> Self {
        Self { key, stored }
    }

    /// The custom key.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The stored text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.stored
    }
}

impl fmt::Debug for CustomValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CustomValue")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// A value the store writes (`SystemConfigUpsert::value`, feature `store`): a
/// registered setting's checked value or a custom key's value, both made by the registry
/// ([`ConfigRegistry::value_to_storage_for_key`](crate::system::ConfigRegistry::value_to_storage_for_key)
/// decides which).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageValue {
    /// A registered setting's value, checked.
    Registered(CheckedValue),
    /// A custom key's value.
    Custom(CustomValue),
}

impl StorageValue {
    /// The key.
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::Registered(value) => value.key(),
            Self::Custom(value) => value.key(),
        }
    }

    /// The stored text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Registered(value) => value.as_str(),
            Self::Custom(value) => value.as_str(),
        }
    }
}

impl From<CheckedValue> for StorageValue {
    fn from(value: CheckedValue) -> Self {
        Self::Registered(value)
    }
}

impl From<CustomValue> for StorageValue {
    fn from(value: CustomValue) -> Self {
        Self::Custom(value)
    }
}
