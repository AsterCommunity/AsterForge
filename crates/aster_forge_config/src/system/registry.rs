//! Configuration definition registry.
//!
//! Product crates register their keys here as static metadata. The registry is
//! then shared by default initialization, validation, admin APIs, frontend
//! settings pages, and code-generated documentation without every subsystem
//! inventing its own copy of the same definition list.

use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;
use std::marker::PhantomData;

mod group;
mod storage_value;

pub use group::ConfigGroup;
pub use storage_value::{CheckedValue, CustomValue, StorageValue};

use crate::system::setting::StoredSetting;
use crate::{
    ConfigCoreError, ConfigDefinitionProblem, Result,
    system::{
        ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility, SystemConfigEntry,
        validate_storage_value,
    },
};

/// An API value of a registered setting in its storage shape, for the request path: refused
/// for a setting stored sealed, whose value the product seals first.
fn request_storage(definition: &ConfigDefinition, value: &ConfigValue) -> Result<String> {
    if definition.sensitivity == DefinitionSensitivity::Sealed {
        return Err(ConfigCoreError::SealedSetting {
            key: definition.key.to_owned(),
        });
    }
    value
        .to_storage_for_type(definition.value_type)
        .map_err(|error| error.for_key(definition.key))
}

/// The stored values of one registry `R` that a typed read
/// ([`ConfigKey::read`](crate::system::ConfigKey::read)) and a cross-field check
/// ([`ConfigDependencyValidator`]) read from: [`SyncRuntimeConfig<R>`], an
/// `Arc<SyncRuntimeConfig<R>>` (the product's cache behind its `Arc`), [`SyncConfigSnapshot<R>`],
/// and, as test data, a `HashMap<String, String>`, a `BTreeMap<String, String>` or a closure
/// `Fn(&str) -> Option<String>` given to [`ConfigRegistry::lookup`] of that registry.
///
/// Sealed: a setting has one read, [`ConfigKey::read`](crate::system::ConfigKey::read), which
/// parses the stored string into the setting's type. The storage string is not readable outside
/// this crate, and no other type can be a lookup.
///
/// `R` is the registry's marker type, which
/// [`define_config_registry!`](crate::define_config_registry) declares (#613): a key reads only
/// the values of the registry that declared it, so a key of another registry, declared over the
/// same stored key with another type, does not compile against this registry's cache (see
/// [`ConfigKey`](crate::system::ConfigKey)).
///
/// Calling or implementing its method takes a `Seal`, a type no code outside this crate can
/// name (and none can make):
///
/// ```compile_fail,E0603
/// use aster_forge_config::system::registry::Seal;
/// ```
///
/// [`SyncRuntimeConfig<R>`]: crate::system::SyncRuntimeConfig
/// [`SyncConfigSnapshot<R>`]: crate::system::SyncConfigSnapshot
pub trait ConfigValueLookup<R> {
    /// The storage string for `key`. Only this crate can call it or implement it: it takes a
    /// `Seal`, which only this crate can name or make.
    #[doc(hidden)]
    fn stored_value(&self, key: &str, seal: Seal) -> Option<String>;
}

/// What [`ConfigValueLookup::stored_value`] takes, so that only this crate calls it or
/// implements it: public in this private module, so it can appear in the public method, but it
/// cannot be named or made outside this crate.
#[derive(Clone, Copy, Debug)]
pub struct Seal(());

/// The storage string for `key` in `lookup`.
pub(crate) fn stored<R>(
    lookup: &(impl ConfigValueLookup<R> + ?Sized),
    key: &str,
) -> Option<String> {
    lookup.stored_value(key, Seal(()))
}

/// Stored values given as test data, read as the values of one registry: what
/// [`ConfigRegistry::lookup`] returns, over a `HashMap<String, String>`, a
/// `BTreeMap<String, String>` or a closure `Fn(&str) -> Option<String>`.
pub struct RegistryLookup<R, L> {
    values: L,
    registry: PhantomData<fn() -> R>,
}

impl<R, L> std::fmt::Debug for RegistryLookup<R, L> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegistryLookup")
            .finish_non_exhaustive()
    }
}

/// Raw stored values, by key: what a [`RegistryLookup`] reads. Public in this private module, so
/// it can bound [`ConfigRegistry::lookup`], but no code outside this crate can name it or
/// implement it.
pub trait RawValues {
    fn raw_value(&self, key: &str) -> Option<String>;
}

impl<S: BuildHasher> RawValues for HashMap<String, String, S> {
    fn raw_value(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl RawValues for BTreeMap<String, String> {
    fn raw_value(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl<F> RawValues for F
where
    F: Fn(&str) -> Option<String>,
{
    fn raw_value(&self, key: &str) -> Option<String> {
        self(key)
    }
}

impl<R, L: RawValues> ConfigValueLookup<R> for RegistryLookup<R, L> {
    fn stored_value(&self, key: &str, _: Seal) -> Option<String> {
        self.values.raw_value(key)
    }
}

/// Product-owned cross-field validator of a setting of the registry `R`: it reads the other
/// settings of that registry with [`ConfigKey::read`](crate::system::ConfigKey::read).
/// Register each participant and enforce the rule on every key that can break it. An
/// unregistered custom key has no typed read or validator; its writes and deletion are outside
/// the cross-key guarantee.
pub type ConfigDependencyValidator<R> =
    fn(lookup: &dyn ConfigValueLookup<R>, key: &str, normalized_value: &str) -> Result<()>;

/// The registry entry of one setting, which
/// [`define_config_group!`](crate::define_config_group) builds from the setting's
/// declaration: its key, value type, default and write check come from the key's type, so they
/// cannot disagree with how the setting is read. The rest is metadata, set with the
/// declaration's builder methods ([`ConfigDeclaration`]); by default a setting is private,
/// system-owned, takes effect without a restart and is not sensitive.
///
/// ```
/// # use aster_forge_config::system::ConfigVisibility;
/// # use aster_forge_utils::setting::Switch;
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [Auth];
/// }
/// aster_forge_config::define_config_group! {
///     group Auth: ConfigGroup<Product>;
///     const SIGNUP_OPEN: Switch = ("signup_open", || Switch::from(false))
///         .i18n("signup_open_label", "signup_open_desc")
///         .in_category("auth")
///         .described("Whether visitors can sign up")
///         .visible_to(ConfigVisibility::Public);
/// }
/// # fn main() {
/// let definition = REGISTRY.get("signup_open").expect("declared");
/// assert_eq!(definition.key(), "signup_open");
/// assert_eq!(definition.default_storage(), "false");
/// # }
/// ```
#[derive(Clone, Copy)]
pub struct ConfigDefinition {
    key: &'static str,
    value_type: ConfigValueType,
    setting: &'static dyn StoredSetting,
    label_i18n_key: &'static str,
    description_i18n_key: &'static str,
    requires_restart: bool,
    sensitivity: DefinitionSensitivity,
    visibility: ConfigVisibility,
    category: &'static str,
    description: &'static str,
}

impl ConfigDefinition {
    /// The definition of `setting`, stored under `key` as `value_type`, with the default
    /// metadata; a sealed setting (`SettingValue::SEALED`) is
    /// [`DefinitionSensitivity::Sealed`], which is sensitive.
    pub(crate) const fn of(
        key: &'static str,
        value_type: ConfigValueType,
        sensitivity: DefinitionSensitivity,
        setting: &'static dyn StoredSetting,
    ) -> Self {
        Self {
            key,
            value_type,
            setting,
            label_i18n_key: "",
            description_i18n_key: "",
            requires_restart: false,
            sensitivity,
            visibility: ConfigVisibility::Private,
            category: "",
            description: "",
        }
    }

    /// The stored key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The stored and API value kind, from the setting's type.
    #[must_use]
    pub const fn value_type(&self) -> ConfigValueType {
        self.value_type
    }

    /// The default, as it is stored.
    #[must_use]
    pub fn default_storage(&self) -> String {
        self.setting.default_storage()
    }

    /// The frontend i18n key of the label.
    #[must_use]
    pub const fn label_i18n_key(&self) -> &'static str {
        self.label_i18n_key
    }

    /// The frontend i18n key of the description.
    #[must_use]
    pub const fn description_i18n_key(&self) -> &'static str {
        self.description_i18n_key
    }

    /// Whether a change takes effect only after a restart.
    #[must_use]
    pub const fn requires_restart(&self) -> bool {
        self.requires_restart
    }

    /// Whether the value is redacted in presentation and audit output.
    #[must_use]
    pub const fn is_sensitive(&self) -> bool {
        matches!(
            self.sensitivity,
            DefinitionSensitivity::Sensitive | DefinitionSensitivity::Sealed
        )
    }

    /// Whether the value is stored sealed (its setting type is
    /// [`SealedSecret`](crate::system::SealedSecret)): the request path refuses it, and the
    /// product writes it as an envelope through [`ConfigRegistry::normalize_value`].
    #[must_use]
    pub const fn is_sealed(&self) -> bool {
        matches!(self.sensitivity, DefinitionSensitivity::Sealed)
    }

    /// Who may read the value.
    #[must_use]
    pub const fn visibility(&self) -> ConfigVisibility {
        self.visibility
    }

    /// The product-defined category.
    #[must_use]
    pub const fn category(&self) -> &'static str {
        self.category
    }

    /// The backend-facing description.
    #[must_use]
    pub const fn description(&self) -> &'static str {
        self.description
    }
}

/// A setting's declaration in [`define_config_group!`](crate::define_config_group): its
/// [`ConfigDefinition`] and its cross-field check, which reads the other settings of the registry
/// `R`. Made from the declared key; the macro's builder calls (`.in_category("site")`, ...) are
/// these methods.
pub struct ConfigDeclaration<R> {
    definition: ConfigDefinition,
    validator: Option<ConfigDependencyValidator<R>>,
}

impl<R> Clone for ConfigDeclaration<R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R> Copy for ConfigDeclaration<R> {}

impl<R> std::fmt::Debug for ConfigDeclaration<R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigDeclaration")
            .field("definition", &self.definition)
            .field("validated", &self.validator.is_some())
            .finish()
    }
}

impl<R> ConfigDeclaration<R> {
    /// The declaration of a setting with its default metadata and no cross-field check.
    pub(crate) const fn of(definition: ConfigDefinition) -> Self {
        Self {
            definition,
            validator: None,
        }
    }

    /// The setting's definition.
    #[must_use]
    pub const fn definition(&self) -> &ConfigDefinition {
        &self.definition
    }

    /// The frontend i18n keys of the label and the description; [`Self::described`] is the
    /// backend's own description text.
    #[must_use]
    pub const fn i18n(
        mut self,
        label_i18n_key: &'static str,
        description_i18n_key: &'static str,
    ) -> Self {
        self.definition.label_i18n_key = label_i18n_key;
        self.definition.description_i18n_key = description_i18n_key;
        self
    }

    /// The product-defined category.
    #[must_use]
    pub const fn in_category(mut self, category: &'static str) -> Self {
        self.definition.category = category;
        self
    }

    /// The backend-facing description stored with the row.
    #[must_use]
    pub const fn described(mut self, description: &'static str) -> Self {
        self.definition.description = description;
        self
    }

    /// A change takes effect only after a restart.
    #[must_use]
    pub const fn restart_required(mut self) -> Self {
        self.definition.requires_restart = true;
        self
    }

    /// The value is redacted in presentation and audit output.
    #[must_use]
    pub const fn sensitive(mut self) -> Self {
        // A sealed setting stays sealed: sealed is the stronger form of sensitive.
        if matches!(self.definition.sensitivity, DefinitionSensitivity::Plain) {
            self.definition.sensitivity = DefinitionSensitivity::Sensitive;
        }
        self
    }

    /// Who may read the value (private by default).
    #[must_use]
    pub const fn visible_to(mut self, visibility: ConfigVisibility) -> Self {
        self.definition.visibility = visibility;
        self
    }

    /// A cross-field check, run on the normalized value with the other stored values.
    #[must_use]
    pub const fn validated_with(mut self, validate: ConfigDependencyValidator<R>) -> Self {
        self.validator = Some(validate);
        self
    }
}

impl std::fmt::Debug for ConfigDefinition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigDefinition")
            .field("key", &self.key)
            .field("value_type", &self.value_type)
            .field("requires_restart", &self.requires_restart)
            .field("sensitivity", &self.sensitivity)
            .field("visibility", &self.visibility)
            .field("category", &self.category)
            .finish_non_exhaustive()
    }
}

/// How a definition's value is protected; sealed implies sensitive, so the two can't disagree.
/// Crate-private: products declare it with [`ConfigDeclaration::sensitive`] and the setting's
/// type (`SettingValue::SEALED`), and read it with [`ConfigDefinition::is_sensitive`] and
/// [`ConfigDefinition::is_sealed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefinitionSensitivity {
    /// Shown and audited as it is.
    Plain,
    /// Redacted in presentation and audit output.
    Sensitive,
    /// Stored sealed, and redacted.
    Sealed,
}

/// Seed row produced from a registry definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSeedRecord {
    /// Stable storage key.
    pub key: String,
    /// Normalized storage string.
    pub value: String,
    /// Storage and API value kind.
    pub value_type: ConfigValueType,
    /// Whether changes require restart before they can take effect.
    pub requires_restart: bool,
    /// Whether values should be redacted in presentation and audit output.
    pub is_sensitive: bool,
    /// Source of this seeded value.
    pub source: ConfigSource,
    /// Default consumer visibility.
    pub visibility: ConfigVisibility,
    /// Product-defined category.
    pub category: String,
    /// Backend-facing description.
    pub description: String,
}

/// Which registry made a [`CheckedValue`] (#522): the [`TypeId`](core::any::TypeId) of the
/// marker type `R` of a [`ConfigRegistry<R>`], which each
/// [`define_config_registry!`](crate::define_config_registry) invocation declares, so no other
/// registry carries the id, even one over the same definitions; there is no way to make one from
/// text or to read one out. Compared by value, never by address.
///
/// ```compile_fail,E0423
/// // No constructor: an id cannot be made, so it cannot be copied from another registry.
/// let id = aster_forge_config::system::RegistryId(core::any::TypeId::of::<()>());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegistryId(core::any::TypeId);

/// Static registry of product configuration definitions, of the registry marker type `R`. Built
/// by [`define_config_registry!`](crate::define_config_registry), which declares `R`, lists the
/// groups that declare the registry's keys ([`define_config_group!`](crate::define_config_group)),
/// checks the keys at compile time and gives the registry its [`RegistryId`].
pub struct ConfigRegistry<R: 'static> {
    id: RegistryId,
    groups: &'static [&'static [ConfigDeclaration<R>]],
    len: usize,
}

impl<R: 'static> std::fmt::Debug for ConfigRegistry<R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigRegistry")
            .field("id", &self.id)
            .field("groups", &self.groups)
            .field("len", &self.len)
            .finish()
    }
}

impl<R: 'static> ConfigRegistry<R> {
    /// The registry [`define_config_registry!`](crate::define_config_registry) builds over the
    /// declarations of the groups it lists, its id the `TypeId` of its marker `R`. Public only
    /// because exported macros expand in the caller's crate; call the macro.
    #[doc(hidden)]
    #[must_use]
    pub const fn __from_macro(groups: &'static [&'static [ConfigDeclaration<R>]]) -> Self {
        let mut len = 0_usize;
        let mut rest = groups;
        while let [group, others @ ..] = rest {
            len = len.saturating_add(group.len());
            rest = others;
        }
        Self {
            id: RegistryId(core::any::TypeId::of::<R>()),
            groups,
            len,
        }
    }

    /// Every declaration, group by group, in declaration order.
    fn declarations(&self) -> Declarations<R> {
        Declarations {
            groups: self.groups.iter(),
            current: [].iter(),
            remaining: self.len,
        }
    }
}

/// Every declaration of a registry, group by group: an exact-size walk over its groups' slices.
struct Declarations<R: 'static> {
    groups: std::slice::Iter<'static, &'static [ConfigDeclaration<R>]>,
    current: std::slice::Iter<'static, ConfigDeclaration<R>>,
    remaining: usize,
}

impl<R: 'static> Iterator for Declarations<R> {
    type Item = &'static ConfigDeclaration<R>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(declaration) = self.current.next() {
                self.remaining = self.remaining.saturating_sub(1);
                return Some(declaration);
            }
            self.current = self.groups.next()?.iter();
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<R: 'static> ExactSizeIterator for Declarations<R> {}

impl<R: 'static> ConfigRegistry<R> {
    /// This registry's id, which every [`CheckedValue`] it makes carries.
    #[must_use]
    pub const fn id(&self) -> RegistryId {
        self.id
    }

    /// `values`, read as the stored values of this registry: test data for
    /// [`ConfigKey::read`](crate::system::ConfigKey::read) and for this registry's checks, a
    /// `HashMap<String, String>`, a `BTreeMap<String, String>` or a closure
    /// `Fn(&str) -> Option<String>`.
    #[must_use]
    pub fn lookup<L: RawValues>(&self, values: L) -> RegistryLookup<R, L> {
        RegistryLookup {
            values,
            registry: PhantomData,
        }
    }

    /// Every registered definition: group by group in the order the registry lists them, each
    /// group's in declaration order.
    #[must_use = "an iterator does nothing unless consumed"]
    pub fn definitions(&self) -> impl ExactSizeIterator<Item = &'static ConfigDefinition> {
        self.declarations()
            .map(|declaration| &declaration.definition)
    }

    /// Returns the definition for `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&'static ConfigDefinition> {
        self.position(key)
            .map(|(_, declaration)| &declaration.definition)
    }

    /// Returns whether `key` is registered.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Returns the definition for `key` or an unknown-key error.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the requested configuration key is not registered.
    pub fn require(&self, key: &str) -> Result<&'static ConfigDefinition> {
        self.get(key).ok_or_else(|| ConfigCoreError::UnknownKey {
            key: key.to_owned(),
        })
    }

    /// The index and the declaration of `key`.
    fn position(&self, key: &str) -> Option<(usize, &'static ConfigDeclaration<R>)> {
        self.declarations()
            .enumerate()
            .find(|(_, declaration)| declaration.definition.key == key)
    }

    /// Validates that all categories belong to `allowed_categories`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when a definition category violates registry constraints.
    pub fn validate_categories(&self, allowed_categories: &[&str]) -> Result<()> {
        for definition in self.definitions() {
            if !allowed_categories.contains(&definition.category) {
                return Err(ConfigCoreError::InvalidDefinition {
                    key: definition.key,
                    problem: ConfigDefinitionProblem::UnknownCategory {
                        category: definition.category,
                    },
                });
            }
        }
        Ok(())
    }

    /// Validates and normalizes a logical value for a known key.
    ///
    /// Which entry to use (#613): a write of a stored string whose key may be a custom one (an
    /// admin save, an import, a CLI) is [`Self::storage_value`], which calls this for a registered
    /// key; a request's [`ConfigValue`] is [`Self::value_to_storage_for_key`]. Call this directly
    /// when the key is known to be registered and the [`CheckedValue`] itself is needed: the
    /// envelope of a setting stored sealed, which the request path refuses.
    ///
    /// Runs, in order: key lookup, input structure validation, parsing as the setting's type and
    /// storing its `Display`, output structure validation, and the optional dependency
    /// validator. The dependency validator receives the normalized value and the caller-supplied
    /// lookup.
    ///
    /// The input must use the definition's logical storage shape, for example a JSON string
    /// array for `string_array`. The result is the [`CheckedValue`] the store writes: the only
    /// way to write a registered setting (#522). A setting stored sealed
    /// ([`SealedSecret`](crate::system::SealedSecret)) is checked in its sealed form and takes
    /// only an envelope: the product checks the plaintext by its own rules, seals it, and passes
    /// the envelope here.
    ///
    /// The dependency check here is an early check against the caller-supplied lookup: a request
    /// passes the runtime snapshot, so another transaction may change a row the validator read
    /// between this check and the write. It stays the fast refusal for non-writing callers and
    /// the normal case, but it is not the last word for a write. For a key with a validator,
    /// [`SystemConfigStore`] checks an upsert, single-value seed or rewrite against the writing
    /// transaction's rows under the shared dependency lock. Only writers using the same registry
    /// and checking the rule on every participant have a cross-key guarantee (see
    /// [`ConfigDependencyValidator`]). `ensure_defaults` checks the defaults together first,
    /// then checks newly inserted defaults with validators against any stored overrides. It
    /// repairs metadata, not the validity of pre-existing values.
    /// This method has no persistence, snapshot, audit, or notification side effects.
    ///
    /// [`SystemConfigStore`]: crate::system::SystemConfigStore
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the key is unknown, either structure check fails, the
    /// value does not parse into the setting's type ([`ConfigCoreError::InvalidTypedValue`]), or the
    /// dependency validator rejects it. Later stages do not run after a failure.
    pub fn normalize_value(
        &self,
        lookup: &dyn ConfigValueLookup<R>,
        key: &str,
        value: &str,
    ) -> Result<CheckedValue> {
        let (index, declaration) =
            self.position(key)
                .ok_or_else(|| ConfigCoreError::UnknownKey {
                    key: key.to_owned(),
                })?;
        let definition = &declaration.definition;
        validate_storage_value(definition.value_type, value).map_err(|error| error.for_key(key))?;
        // A boolean is stored as exactly `true` or `false`, which every boolean setting type
        // (`bool`, `Switch`) reads as it is; the structure check accepts surrounding whitespace.
        let value = if definition.value_type == ConfigValueType::Boolean {
            value.trim()
        } else {
            value
        };

        let normalized = definition.setting.normalize(value).map_err(|source| {
            ConfigCoreError::InvalidTypedValue {
                key: key.to_owned(),
                source,
            }
        })?;
        validate_storage_value(definition.value_type, &normalized)
            .map_err(|error| error.for_key(key))?;

        if let Some(validate) = declaration.validator {
            validate(lookup, key, &normalized)?;
        }

        Ok(CheckedValue::new(
            self.id,
            index,
            definition.key,
            normalized,
        ))
    }

    /// Converts an API-facing value into what the store writes, for either a registered key or a
    /// custom key: the one entry for a write whose key comes from a request.
    ///
    /// Registered keys use their declared [`ConfigValueType`] and run through the full registry
    /// normalization pipeline ([`StorageValue::Registered`]). Custom keys are scalar strings
    /// ([`StorageValue::Custom`], as `custom_value` makes), leaving their validation,
    /// visibility, permissions, and persistence policy to the product crate.
    /// For registered keys the order is type conversion, input structure validation, parsing as
    /// the setting's type, output structure validation, then dependency validation. A setting
    /// stored sealed is refused ([`ConfigCoreError::SealedSetting`]), whatever the value: a
    /// request never writes one, the product checks the plaintext, seals it and passes the
    /// envelope to [`Self::normalize_value`]. This method does not persist values or update
    /// runtime state.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError::SealedSetting`] for a sealed setting, and [`ConfigCoreError`]
    /// when conversion or structure validation fails, or a registered key's setting type or
    /// dependency validator rejects the value. Unknown keys use the custom scalar-string path
    /// rather than returning an unknown-key error.
    pub fn value_to_storage_for_key(
        &self,
        lookup: &dyn ConfigValueLookup<R>,
        key: &str,
        value: &ConfigValue,
    ) -> Result<StorageValue> {
        if let Some(definition) = self.get(key) {
            let storage = request_storage(definition, value)?;
            return self
                .normalize_value(lookup, key, &storage)
                .map(StorageValue::Registered);
        }
        let storage = value
            .to_storage_for_type(ConfigValueType::String)
            .map_err(|error| error.for_key(key))?;
        self.custom_value(key, &storage).map(StorageValue::Custom)
    }

    /// What the store writes for `key` with `value` in storage form, for either a registered key
    /// or a custom key: the write entry for a stored string (an admin save of the stored form, an
    /// import, a CLI). A registered setting goes through [`Self::normalize_value`] (a sealed one
    /// takes its envelope), any other key through `custom_value`. A request's
    /// [`ConfigValue`] goes through [`Self::value_to_storage_for_key`] instead.
    ///
    /// # Errors
    ///
    /// As [`Self::normalize_value`] for a registered key; a custom key is never refused here.
    pub fn storage_value(
        &self,
        lookup: &dyn ConfigValueLookup<R>,
        key: &str,
        value: &str,
    ) -> Result<StorageValue> {
        if self.contains_key(key) {
            self.normalize_value(lookup, key, value)
                .map(StorageValue::Registered)
        } else {
            self.custom_value(key, value).map(StorageValue::Custom)
        }
    }

    /// The value of a custom key, already in storage form: a scalar string the store may write.
    /// A key this registry declares is refused: a registered setting is written only through its
    /// check ([`Self::normalize_value`]). Products write custom keys through
    /// [`Self::storage_value`] (#613).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError::RegisteredKeyAsCustom`] for a registered key.
    pub(crate) fn custom_value(&self, key: &str, value: &str) -> Result<CustomValue> {
        if self.contains_key(key) {
            return Err(ConfigCoreError::RegisteredKeyAsCustom {
                key: key.to_owned(),
            });
        }
        Ok(CustomValue::new(key.to_owned(), value.to_owned()))
    }

    /// Applies definition metadata to a system-owned stored row.
    #[must_use]
    pub fn apply_definition(&self, mut config: SystemConfigEntry) -> SystemConfigEntry {
        if config.source != ConfigSource::System {
            return config;
        }

        let Some(definition) = self.get(&config.key) else {
            return config;
        };

        config.value_type = definition.value_type;
        config.requires_restart = definition.requires_restart;
        config.is_sensitive = definition.is_sensitive();
        config.visibility = definition.visibility;
        config.category = definition.category.to_string();
        config.description = definition.description.to_string();
        config
    }

    /// Builds default seed rows from the registry.
    ///
    /// Defaults are normalized in registry order ([`Self::definitions`]). A validator reads
    /// earlier settings in normalized form. For a later setting, `ConfigKey::read` returns its
    /// declared default. Use stable defaults that round-trip through their storage type.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when a default fails structure validation, normalization,
    /// or dependency validation.
    pub fn default_seed_records(&self) -> Result<Vec<ConfigSeedRecord>> {
        let mut seeded = BTreeMap::<String, String>::new();
        let mut rows = Vec::with_capacity(self.len);

        for definition in self.definitions() {
            let raw = definition.default_storage();
            let normalized = self
                .normalize_value(
                    &self.lookup(|key: &str| seeded.get(key).cloned()),
                    definition.key,
                    &raw,
                )?
                .into_stored();
            seeded.insert(definition.key.to_string(), normalized.clone());
            rows.push(ConfigSeedRecord {
                key: definition.key.to_string(),
                value: normalized,
                value_type: definition.value_type,
                requires_restart: definition.requires_restart,
                is_sensitive: definition.is_sensitive(),
                source: ConfigSource::System,
                visibility: definition.visibility,
                category: definition.category.to_string(),
                description: definition.description.to_string(),
            });
        }

        Ok(rows)
    }
}

/// What a [`SystemConfigStore`](crate::system::SystemConfigStore) needs of its registry,
/// whatever its marker type: the store is not generic over the registry (products name it in
/// their state), so [`SystemConfigStoreConfig`](crate::system::SystemConfigStoreConfig) keeps
/// its `&'static ConfigRegistry<R>` as this view. A shared reference to a static, no allocation.
#[cfg(feature = "store")]
pub(crate) trait StoreRegistry: Sync + std::fmt::Debug {
    fn id(&self) -> RegistryId;
    fn get(&self, key: &str) -> Option<&'static ConfigDefinition>;
    fn definition_at(&self, index: usize) -> Option<&'static ConfigDefinition>;
    fn needs_seed_lock(&self) -> bool;
    fn has_dependency_validator(&self, key: &str) -> bool;
    /// Typed reads of keys absent from `values` use their declared defaults.
    fn check(
        &self,
        values: &HashMap<String, String>,
        key: &str,
        value: &str,
    ) -> Result<CheckedValue>;
    fn default_seed_records(&self) -> Result<Vec<ConfigSeedRecord>>;
}

#[cfg(feature = "store")]
impl<R: 'static> StoreRegistry for ConfigRegistry<R> {
    fn id(&self) -> RegistryId {
        self.id
    }

    fn get(&self, key: &str) -> Option<&'static ConfigDefinition> {
        Self::get(self, key)
    }

    fn definition_at(&self, index: usize) -> Option<&'static ConfigDefinition> {
        self.declarations()
            .nth(index)
            .map(|declaration| &declaration.definition)
    }

    fn needs_seed_lock(&self) -> bool {
        self.declarations().any(|entry| entry.validator.is_some())
    }

    /// Whether the setting `key` has a dependency validator, which reads other stored values: a
    /// store checks it against its rows, and any other setting against none.
    fn has_dependency_validator(&self, key: &str) -> bool {
        self.position(key)
            .is_some_and(|(_, declaration)| declaration.validator.is_some())
    }

    fn check(
        &self,
        values: &HashMap<String, String>,
        key: &str,
        value: &str,
    ) -> Result<CheckedValue> {
        self.normalize_value(
            &self.lookup(|name: &str| values.get(name).cloned()),
            key,
            value,
        )
    }

    fn default_seed_records(&self) -> Result<Vec<ConfigSeedRecord>> {
        Self::default_seed_records(self)
    }
}

#[cfg(test)]
mod tests;
