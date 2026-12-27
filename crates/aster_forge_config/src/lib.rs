//! Shared runtime configuration primitives for Aster services.
//!
//! This crate owns product-neutral configuration mechanics: typed configuration
//! definitions, registry construction, storage value conversion, in-process
//! runtime snapshots, reload diffing, and cross-process reload notifications.
//! Product crates still own their config keys, localized labels, domain-specific
//! setting types, and any derived runtime state that is built from configuration values.
//!
//! The crate has two domains, each a public module: [`file`](mod@file) is the product's
//! `config.toml` (its write path, key migrations, generated secrets, environment keys and section
//! validation), and [`system`](mod@system) is the runtime system configuration stored in the
//! database (definitions, values, snapshots, the table, its Forge migrations and reload
//! notifications). The root keeps what both share: the validation contract, the loader and the
//! error types.
//!
//! Features beyond the core:
//!
//! - `store`: the `aster_forge_system_config` table, owned by this crate (RFC 0001):
//!   `SystemConfigStore`, a `ForgeStore` built from a `ForgeReady`. Runtime-only consumers enable
//!   this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and the
//!   legacy-table import (`legacy`), for the component that runs the migrations.
//! - `generated-secrets`: `file::generated_secrets`: secrets generated on first start and written
//!   back to `config.toml`.
//! - `config-migrations`: `file::migrations`: declared migrations of renamed, reshaped and
//!   removed `config.toml` keys, applied at startup. Both rewrite the file through
//!   `file::write`, its one write path.
//! - `test-support-notification` (`[dev-dependencies]` only, no database feature):
//!   `testing::ScriptedConfigNotifier` (records published reload messages, with scripted publish
//!   failures and a failing subscription), `InMemoryConfigNotifier::published` and
//!   `ConfigSyncRuntime::disabled_for`.
//! - `test-support` (implies `store`, `aster_forge_db/test-support` and
//!   `test-support-notification`; `[dev-dependencies]` only): `SystemConfigStore::delete_any`,
//!   which deletes a system row too, for tests simulating a lost row, and
//!   `testing::assert_setting_round_trips`, which checks a setting type stores what it reads.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

extern crate self as aster_forge_config;

/// Configuration validation contract, the one way a configuration value is validated.
///
/// A leaf section implements it by hand; a root (or a nested group of sections) derives it with
/// [`ValidateConfig`], which validates every field and then the struct's cross-section rules.
/// A Forge config type gets its implementation from the `aster_forge_config` feature named after
/// its crate: `aster_forge_db::DatabaseConfigInput` needs `db`.
/// `aster_forge_logging::LoggingConfig` has it in every build, as config logs through
/// `aster_forge_logging` anyway.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a validated configuration section",
    label = "this field's type does not implement `ValidatableConfig`",
    note = "a Forge config type is validated through the matching `aster_forge_config` feature: \
            `aster_forge_db::DatabaseConfigInput` needs `aster_forge_config/db`",
    note = "a product's own section implements `aster_forge_config::ValidatableConfig` itself, \
            returning `Ok(())` when it has no rules"
)]
pub trait ValidatableConfig {
    /// Validates invariants owned by this configuration value.
    ///
    /// # Errors
    /// Returns a configuration error when an invariant is violated.
    fn validate(&self) -> Result<()>;
}

/// Loads an already-deserialized configuration and validates it with
/// [`ValidatableConfig::validate`]: for a root that derives [`ValidateConfig`], every section in
/// declaration order, then the root's cross-section rules.
///
/// Applications use this entry point after choosing their deserializer instead of duplicating
/// the validation sequence. A configuration value that was not loaded (built in memory, changed
/// after loading, kept in an `Arc<T>`) is validated by calling `validate()` on it: the one way,
/// which runs the same sections and rules (#102).
///
/// # Errors
/// Returns [`ConfigCoreError::Load`] holding the loader's error (its text only through
/// [`ConfigCoreError::operator_detail`]), or a section/root validation error.
pub fn load_config<T, E, F>(loader: F) -> Result<T>
where
    T: ValidatableConfig,
    E: std::error::Error + Send + Sync + 'static,
    F: FnOnce() -> std::result::Result<T, E>,
{
    let config = loader().map_err(|error| ConfigCoreError::Load(LoaderError::new(error)))?;
    config.validate()?;
    Ok(config)
}

/// Implements [`ValidatableConfig`] for a root (or nested) configuration struct: its `validate()`
/// validates every field, in declaration order, then runs the struct's cross-section rules, the
/// function named by `#[validate_config(cross_section = path::to::rules)]`
/// (`fn(&Self) -> aster_forge_config::Result<()>`). Without the attribute there are no
/// cross-section rules. A field that is itself a derived struct validates its own fields the same
/// way; a leaf section implements [`ValidatableConfig`] by hand.
///
/// ```
/// use aster_forge_config::{ConfigCoreError, ValidatableConfig, ValidateConfig};
///
/// #[derive(ValidateConfig)]
/// #[validate_config(cross_section = Config::cross_section)]
/// struct Config {
///     logging: aster_forge_logging::LoggingConfig,
/// }
///
/// impl Config {
///     /// Rules between sections; they run after every section passed.
///     fn cross_section(&self) -> aster_forge_config::Result<()> {
///         Ok(())
///     }
/// }
///
/// // A configuration built in memory (a test, a CLI override) gets the same checks as a loaded
/// // one, through the one entry point.
/// let config = Config {
///     logging: aster_forge_logging::LoggingConfig::default(),
/// };
/// config.validate()?;
/// # Ok::<(), ConfigCoreError>(())
/// ```
///
/// The derive is the struct's only `validate()`: a hand-written implementation next to it does
/// not compile, so a root cannot validate its own sections a second time or skip them.
///
/// ```compile_fail,E0119
/// #[derive(aster_forge_config::ValidateConfig)]
/// struct Root {
///     logging: aster_forge_logging::LoggingConfig,
/// }
///
/// impl aster_forge_config::ValidatableConfig for Root {
///     fn validate(&self) -> aster_forge_config::Result<()> {
///         Ok(())
///     }
/// }
/// ```
///
/// Every field must implement the contract:
///
/// ```compile_fail,E0277
/// struct UnvalidatedSection;
/// #[derive(aster_forge_config::ValidateConfig)]
/// struct Root { section: UnvalidatedSection }
/// ```
#[cfg_attr(
    not(feature = "db"),
    doc = "Without the `db` feature, `aster_forge_db::DatabaseConfigInput` is not a section \\
           either; the error's note names the feature. With `db` the same root compiles (the \\
           paired doctest under that feature), so the feature is the only difference:",
    doc = "",
    doc = "```compile_fail,E0277",
    doc = "#[derive(aster_forge_config::ValidateConfig)]",
    doc = "struct Root { database: aster_forge_db::DatabaseConfigInput }",
    doc = "```"
)]
#[cfg_attr(
    feature = "db",
    doc = "With the `db` feature, `aster_forge_db::DatabaseConfigInput` is a section (without it \\
           the same root does not compile; the paired `compile_fail` doctest):",
    doc = "",
    doc = "```",
    doc = "#[derive(aster_forge_config::ValidateConfig)]",
    doc = "struct Root { database: aster_forge_db::DatabaseConfigInput }",
    doc = "```"
)]
///
/// `aster_forge_logging::LoggingConfig` is a section in every build:
///
/// ```
/// #[derive(aster_forge_config::ValidateConfig)]
/// struct Root { logging: aster_forge_logging::LoggingConfig }
/// ```
pub use aster_forge_config_macros::ValidateConfig;

mod error;
pub mod file;
pub mod system;
#[cfg(any(test, feature = "test-support", feature = "test-support-notification"))]
pub mod testing;

pub use error::{
    BoxedError, ConfigCoreError, ConfigDefinitionProblem, ConfigNotificationError,
    ConfigSettingProblem, ConfigValueProblem, LoaderError, Result,
};
/// Declares a registry: its marker type and the groups that declare its settings
/// ([`define_config_group!`]), and builds the static [`ConfigRegistry`](system::ConfigRegistry)
/// over them: the only way to build a registry (#613).
///
/// `pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [site::Site, auth::Auth];` declares the
/// registry, its marker type `Product` and the groups it lists. A product declares one group per
/// domain module, each next to the code that reads it, and lists them here; a small registry
/// lists one group declared beside it. The registry holds every group's definitions, group by
/// group in the order listed.
///
/// The macro refuses the mistakes a registry can make, at compile time:
///
/// - a key of another registry: a key reads only `ConfigValueLookup<Product>`, the cache and
///   snapshots of its own registry (`SyncRuntimeConfig<Product>`, `SyncConfigSnapshot<Product>`),
///   so a setting has one read path, [`ConfigKey::read`](system::ConfigKey::read), as the type
///   its registry declares (see [`ConfigKey`](system::ConfigKey));
/// - a duplicate key, in one group or across two, and a key that is empty or only whitespace;
/// - a group the registry does not list ([`ConfigGroup`](system::ConfigGroup)).
///
/// A product names its cache with one alias, `type RuntimeConfig = SyncRuntimeConfig<Product>;`.
///
/// ```
/// use aster_forge_config::system::SyncRuntimeConfig;
///
/// mod settings {
///     aster_forge_config::define_config_registry! {
///         /// The product's settings.
///         pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [site::Site, auth::Auth];
///     }
///
///     pub mod site {
///         use aster_forge_config::system::{ConfigVisibility, MultilineText};
///
///         use super::Product;
///
///         aster_forge_config::define_config_group! {
///             /// The site's settings.
///             pub group Site: ConfigGroup<Product>;
///
///             /// The site's name.
///             pub const SITE_NAME: String = ("site_name", String::new)
///                 .in_category("site")
///                 .visible_to(ConfigVisibility::Public);
///             pub const FOOTER: MultilineText = ("footer", MultilineText::default);
///         }
///     }
///
///     pub mod auth {
///         use aster_forge_utils::setting::Switch;
///
///         use super::Product;
///
///         aster_forge_config::define_config_group! {
///             /// The sign-in settings.
///             pub group Auth: ConfigGroup<Product>;
///
///             pub const SIGNUP_OPEN: Switch = ("signup_open", || Switch::from(false));
///         }
///     }
/// }
/// type RuntimeConfig = SyncRuntimeConfig<settings::Product>;
///
/// # fn main() {
/// let cache: std::sync::Arc<RuntimeConfig> =
///     RuntimeConfig::load_at_startup(Vec::new()).into_config();
/// assert!(settings::CONFIG_REGISTRY.contains_key("site_name"));
/// assert!(settings::CONFIG_REGISTRY.contains_key("signup_open"));
/// assert_eq!(settings::CONFIG_REGISTRY.definitions().len(), 3);
/// assert_eq!(settings::site::SITE_NAME.read(&*cache).unwrap(), "");
/// # }
/// ```
///
/// The listed paths resolve as from the declaring module. The registry's
/// [`RegistryId`](system::RegistryId) is the marker's `TypeId`, so no two registries share one,
/// and the store writes only the [`CheckedValue`](system::CheckedValue)s of its own registry
/// (#522).
///
/// A key declared anywhere but in a group does not compile:
///
/// ```compile_fail,E0624
/// const SHADOW: aster_forge_config::system::ConfigKey<String, ()> =
///     aster_forge_config::system::ConfigKey::new("site_name", String::new);
/// ```
///
/// Neither does a duplicate key, in one group:
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [Settings];
/// }
/// aster_forge_config::define_config_group! {
///     group Settings: ConfigGroup<Product>;
///     const SETTING: String = ("duplicate", String::new);
///     const OTHER: bool = ("duplicate", || false);
/// }
/// # fn main() {}
/// ```
///
/// or across two:
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [Site, Auth];
/// }
/// aster_forge_config::define_config_group! {
///     group Site: ConfigGroup<Product>;
///     const SETTING: String = ("duplicate", String::new);
/// }
/// aster_forge_config::define_config_group! {
///     group Auth: ConfigGroup<Product>;
///     const OTHER: bool = ("duplicate", || false);
/// }
/// # fn main() {}
/// ```
///
/// (keys of their own compile, in one group and across two:)
///
/// ```
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [Site, Auth];
/// }
/// aster_forge_config::define_config_group! {
///     group Site: ConfigGroup<Product>;
///     const SETTING: String = ("setting", String::new);
///     const FOOTER: String = ("footer", String::new);
/// }
/// aster_forge_config::define_config_group! {
///     group Auth: ConfigGroup<Product>;
///     const OTHER: bool = ("other", || false);
/// }
/// # fn main() {}
/// ```
///
/// Nor an empty or whitespace-only key:
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [Settings];
/// }
/// aster_forge_config::define_config_group! {
///     group Settings: ConfigGroup<Product>;
///     const SETTING: String = (" \u{3000}", String::new);
/// }
/// # fn main() {}
/// ```
///
/// (a key with whitespace around a character compiles:)
///
/// ```
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [Settings];
/// }
/// aster_forge_config::define_config_group! {
///     group Settings: ConfigGroup<Product>;
///     const SETTING: String = (" \u{3000}a", String::new);
/// }
/// # fn main() {}
/// ```
#[macro_export]
macro_rules! define_config_registry {
    (
        $(#[$attribute:meta])* $vis:vis static $name:ident: ConfigRegistry<$marker:ident> =
            [$($($group:ident)::+),* $(,)?];
    ) => {
        #[doc = concat!(
            "The marker type of [`", stringify!($name), "`]: the `R` of its keys ",
            "(`ConfigKey<T, R>`), its cache (`SyncRuntimeConfig<R>`) and its snapshots."
        )]
        $vis struct $marker;
        $(
            impl $crate::system::ConfigGroup<$marker> for $($group)::+ {}
        )*
        $(#[$attribute])*
        $vis static $name: $crate::system::ConfigRegistry<$marker> = {
            const GROUPS: &[&[$crate::system::ConfigDeclaration<$marker>]] =
                &[$(<$($group)::+>::DECLARATIONS),*];
            const _: () = $crate::__assert_unique_config_definition_keys(GROUPS);
            $crate::system::ConfigRegistry::__from_macro(GROUPS)
        };
    };
}

/// Declares settings of a registry, in the module that reads them: a group of
/// [`ConfigKey`](system::ConfigKey)s, which the registry's [`define_config_registry!`] lists. The
/// only way to make a key.
///
/// `pub group Auth: ConfigGroup<Product>;` declares the group, a unit struct `Auth` the registry
/// lists by path, and names the marker type of its registry (imported from the registry's module,
/// or a `crate::` path). Each setting is then a constant: its name, its type, then its stored key
/// and its default, then its definition's builder methods
/// ([`ConfigDeclaration`](system::ConfigDeclaration)). The macro declares
/// `pub const SIGNUP_OPEN: ConfigKey<Switch, Product>` in the declaring module, at the visibility
/// written, and the group's definition of it. The registry must be in the same crate as its
/// groups, and its marker at least as visible as the keys.
///
/// ```
/// mod settings {
///     aster_forge_config::define_config_registry! {
///         pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [auth::Auth];
///     }
///
///     pub mod auth {
///         use aster_forge_config::system::ConfigVisibility;
///         use aster_forge_utils::setting::Switch;
///
///         use super::Product;
///
///         aster_forge_config::define_config_group! {
///             /// The sign-in settings.
///             pub group Auth: ConfigGroup<Product>;
///
///             /// Whether visitors can sign up.
///             pub const SIGNUP_OPEN: Switch = ("signup_open", || Switch::from(false))
///                 .in_category("auth")
///                 .visible_to(ConfigVisibility::Public);
///         }
///     }
/// }
/// # fn main() {
/// assert_eq!(settings::auth::SIGNUP_OPEN.key(), "signup_open");
/// # }
/// ```
///
/// A key declared private stays private:
///
/// ```compile_fail,E0603
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [auth::Auth];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub group Auth: ConfigGroup<Product>;
///             const PEPPER_ROTATION: bool = ("pepper_rotation", || false);
///         }
///     }
/// }
/// fn main() {
///     let _ = product::auth::PEPPER_ROTATION.key();
/// }
/// ```
///
/// (declared public, it is reached where it is declared:)
///
/// ```
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [auth::Auth];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub group Auth: ConfigGroup<Product>;
///             pub const PEPPER_ROTATION: bool = ("pepper_rotation", || false);
///         }
///     }
/// }
/// fn main() {
///     let _ = product::auth::PEPPER_ROTATION.key();
/// }
/// ```
#[macro_export]
macro_rules! define_config_group {
    (
        $(#[$attribute:meta])* $vis:vis group $name:ident: ConfigGroup<$marker:ty>;
        $(
            $(#[$key_attribute:meta])*
            $key_vis:vis const $key:ident: $setting:ty = ($stored:expr, $default:expr $(,)?)
                $(.$method:ident($($argument:expr),* $(,)?))*;
        )*
    ) => {
        $(#[$attribute])*
        $vis struct $name;

        impl $name {
            /// The group's declarations, in declaration order, which its registry lists.
            pub(crate) const DECLARATIONS: &'static [$crate::system::ConfigDeclaration<$marker>] =
                &[$($key.declaration()$(.$method($($argument),*))*),*];
        }

        $(
            $(#[$key_attribute])*
            $key_vis const $key: $crate::system::ConfigKey<$setting, $marker> =
                $crate::system::ConfigKey::__declare::<$name>($stored, $default);
        )*
    };
}

/// Compile-time validation used by [`define_config_registry!`]: every key of every listed group is
/// not blank, and no two keys, in one group or in two, are equal.
///
/// This is public only because exported macros expand in the caller's crate.
#[doc(hidden)]
pub const fn __assert_unique_config_definition_keys<R>(groups: &[&[system::ConfigDeclaration<R>]]) {
    let mut groups = groups;
    while let [declarations, later_groups @ ..] = groups {
        let mut declarations = *declarations;
        while let [declaration, later @ ..] = declarations {
            let key = declaration.definition().key();
            assert!(
                !aster_forge_validation::text::is_blank(key),
                "config definition key cannot be empty"
            );
            // The rest of this group, then every later group.
            assert_key_absent(key, later);
            let mut others = later_groups;
            while let [other_group, more @ ..] = others {
                assert_key_absent(key, other_group);
                others = more;
            }
            declarations = later;
        }
        groups = later_groups;
    }
}

/// Fails const evaluation if one of `declarations` has `key`.
const fn assert_key_absent<R>(key: &str, declarations: &[system::ConfigDeclaration<R>]) {
    let mut declarations = declarations;
    while let [declaration, later @ ..] = declarations {
        assert!(
            !const_str_eq(key, declaration.definition().key()),
            "duplicate config definition key"
        );
        declarations = later;
    }
}

const fn const_str_eq(left: &str, right: &str) -> bool {
    let mut left = left.as_bytes();
    let mut right = right.as_bytes();
    loop {
        match (left, right) {
            ([], []) => return true,
            ([left_byte, left_rest @ ..], [right_byte, right_rest @ ..])
                if *left_byte == *right_byte =>
            {
                left = left_rest;
                right = right_rest;
            }
            _ => return false,
        }
    }
}
