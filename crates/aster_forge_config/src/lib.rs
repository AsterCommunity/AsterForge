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
//! - `test-support` (implies `store`; `[dev-dependencies]` only): `SystemConfigStore::delete_any`,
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
#[cfg(any(test, feature = "test-support"))]
pub mod testing;

pub use error::{
    BoxedError, ConfigCoreError, ConfigDefinitionProblem, ConfigNotificationError,
    ConfigSettingProblem, ConfigValueProblem, LoaderError, Result,
};
/// Declares a registry: its marker type and the [`ConfigGroup`](system::ConfigGroup)s that declare
/// its settings ([`define_config_group!`]), and builds the static
/// [`ConfigRegistry`](system::ConfigRegistry) over them: the only way to build a registry (#613).
///
/// `pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [site::SITE, auth::AUTH];` declares the
/// registry and its marker type `Product`, a zero-sized type whose field is private to a module
/// the macro generates, and grants each listed group the right to declare keys of `Product`
/// ([`ConfigGroupMember`](system::ConfigGroupMember)). A product declares one group per domain
/// module, each next to the code that reads it, and lists them here; a small registry lists one
/// group declared beside it. The registry holds every group's definitions, group by group in the
/// order listed; duplicate keys across all its groups, and keys that are empty or only
/// whitespace, do not compile.
///
/// The marker binds a key to its registry: a key reads only `ConfigValueLookup<Product>`, the
/// cache and snapshots of that registry (`SyncRuntimeConfig<Product>`,
/// `SyncConfigSnapshot<Product>`), so a setting has one read path,
/// [`ConfigKey::read`](system::ConfigKey::read), as the type its registry declares. A product
/// names its cache with one alias, `type RuntimeConfig = SyncRuntimeConfig<Product>;`.
///
/// ```
/// use aster_forge_config::system::SyncRuntimeConfig;
///
/// mod settings {
///     aster_forge_config::define_config_registry! {
///         /// The product's settings.
///         pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [site::SITE, auth::AUTH];
///     }
///
///     pub mod site {
///         use aster_forge_config::system::{ConfigVisibility, MultilineText};
///
///         use super::Product;
///
///         aster_forge_config::define_config_group! {
///             /// The site's settings.
///             pub const SITE: ConfigGroup<Product>;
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
///             pub const AUTH: ConfigGroup<Product>;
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
/// Declare a registry at module level, as a product does: the macro puts the marker, the grants
/// and the registry in a module of their own, which reaches the declaring module's items through
/// `use super::*` and so cannot see the items of a function body around it. The listed paths
/// resolve as from the declaring module (a child module, a `crate::` path, an import), except
/// that `self::` and `super::` would start one module lower.
///
/// The registry's [`RegistryId`](system::RegistryId) is the marker's `TypeId`: no two registries
/// share one, and since a registry is built only with a marker value, no code but the registry's
/// declaration can build one with another registry's id. The store writes only the
/// [`CheckedValue`](system::CheckedValue)s of its own registry (#522).
///
/// A key declared anywhere else does not compile:
///
/// ```compile_fail,E0624
/// const SHADOW: aster_forge_config::system::ConfigKey<String, ()> =
///     aster_forge_config::system::ConfigKey::new("site_name", String::new);
/// ```
///
/// Neither does a duplicate key, in one group or across two:
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
///     const SETTING: String = ("duplicate", String::new);
///     const OTHER: bool = ("duplicate", || false);
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SITE, AUTH];
/// }
/// aster_forge_config::define_config_group! {
///     const SITE: ConfigGroup<Product>;
///     const SETTING: String = ("duplicate", String::new);
/// }
/// aster_forge_config::define_config_group! {
///     const AUTH: ConfigGroup<Product>;
///     const OTHER: bool = ("duplicate", || false);
/// }
/// # fn main() {}
/// ```
///
/// (two keys of their own compile:)
///
/// ```
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SITE, AUTH];
/// }
/// aster_forge_config::define_config_group! {
///     const SITE: ConfigGroup<Product>;
///     const SETTING: String = ("setting", String::new);
/// }
/// aster_forge_config::define_config_group! {
///     const AUTH: ConfigGroup<Product>;
///     const OTHER: bool = ("other", || false);
/// }
/// # fn main() {}
/// ```
///
/// (and two keys of their own in one group:)
///
/// ```
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
///     const SETTING: String = ("setting", String::new);
///     const OTHER: bool = ("other", || false);
/// }
/// # fn main() {}
/// ```
///
/// Nor an empty or whitespace-only key:
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
///     const SETTING: String = (" \u{3000}", String::new);
/// }
/// # fn main() {}
/// ```
///
/// (a key with whitespace around a character compiles:)
///
/// ```
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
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
        // The marker, the grants and the registry live in a module of their own, the only place
        // the marker's private field is visible: no other code, in this module or any other, can
        // make a marker value, so none can grant a group or build a registry of it. Re-exported
        // below.
        #[doc(hidden)]
        #[expect(
            non_snake_case,
            reason = "named after the registry's static, so two registries in one module never clash"
        )]
        mod $name {
            use super::*;
            // The declarations below name the declaring scope's items through this glob; this
            // keeps it in use when they name none (`$name` is this module, seen from there).
            const _: Option<$name::$marker> = None;

            #[doc = concat!(
                "The marker type of [`", stringify!($name), "`]: the `R` of its keys ",
                "(`ConfigKey<T, R>`), its cache (`SyncRuntimeConfig<R>`) and its snapshots. ",
                "Only the registry's declaration can make one."
            )]
            pub struct $marker(());
            $(
                // The grant to the listed group: its token may mint keys of this registry.
                impl $crate::system::ConfigGroupMember<$marker> for $($group)::+::GroupToken {
                    const GRANT: $crate::system::GroupGrant<$marker, Self> =
                        $crate::system::GroupGrant::__grant(&$marker(()));
                }
            )*
            $(#[$attribute])*
            pub static $name: $crate::system::ConfigRegistry<$marker> = {
                // Each group's declarations come from the token this registry grants, so no listed
                // path can be granted for one group's keys and contribute another's.
                const GROUPS: &[$crate::system::ConfigGroup<$marker>] = &[$(
                    <$($group)::+::GroupToken as $crate::system::ConfigGroupDeclarations<$marker>>::GROUP
                ),*];
                const _: () = $crate::__assert_unique_config_definition_keys(GROUPS);
                $crate::system::ConfigRegistry::__from_macro(&$marker(()), GROUPS)
            };
        }
        // The marker and the registry, at the registry's visibility (a glob, in use as soon as
        // either is).
        $vis use $name::*;
    };
}

/// Declares settings of a registry, in the module that reads them: a
/// [`ConfigGroup`](system::ConfigGroup) of [`ConfigKey`](system::ConfigKey)s, which the registry's
/// [`define_config_registry!`] lists. The only way to make a key.
///
/// `pub const AUTH: ConfigGroup<Product>;` names the group and the marker type of its registry
/// (imported from the registry's module, or a `crate::` path). Each setting is then a constant:
/// its name, its type, then its stored key and its default, then its definition's builder methods
/// ([`ConfigDeclaration`](system::ConfigDeclaration)). The macro declares
/// `pub const SIGNUP_OPEN: ConfigKey<Switch, Product>` and the group's definition of it.
///
/// A group mints keys only with the grant of the registry that lists it
/// ([`ConfigGroupMember`](system::ConfigGroupMember)), and only its own declaration can use that
/// grant: the macro makes a token whose field is private to a module the macro generates (`AUTH`,
/// next to the constant, whose `AUTH::GroupToken` the registry names). So no code but the group's
/// declaration (not the module that declares it, its children, its siblings or another crate)
/// mints a key of the registry, and a group the registry does not list does not compile. See
/// [`ConfigGroupMember`](system::ConfigGroupMember) and [`ConfigKey`](system::ConfigKey) for the
/// `compile_fail` proofs.
///
/// ```
/// mod settings {
///     aster_forge_config::define_config_registry! {
///         pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [auth::AUTH];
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
///             pub const AUTH: ConfigGroup<Product>;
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
/// Declare a group at module level, as a registry is: the macro puts the token in a module named
/// after the group, public at the group's visibility so the registry can name it, and the keys and
/// the group's declarations in a module inside it, visible only to the declaring module, which
/// reaches the declaring module's items through `use super::super::*` (so a `super::` or `self::`
/// path in a key's type or default starts two modules lower; import the item instead). Each key is
/// re-exported next to the group at its own visibility, and is reachable at no other. The registry
/// takes the group's declarations from the token it grants
/// ([`ConfigGroupDeclarations`](system::ConfigGroupDeclarations)).
///
/// A key declared private stays private, even in a public group:
///
/// ```compile_fail,E0603
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [auth::AUTH];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub const AUTH: ConfigGroup<Product>;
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
///         pub static REGISTRY: ConfigRegistry<Product> = [auth::AUTH];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub const AUTH: ConfigGroup<Product>;
///             pub const PEPPER_ROTATION: bool = ("pepper_rotation", || false);
///         }
///     }
/// }
/// fn main() {
///     let _ = product::auth::PEPPER_ROTATION.key();
/// }
/// ```
///
/// Nor is it reached through the module the macro puts it in, which only the declaring module
/// sees:
///
/// ```compile_fail,E0603
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [auth::AUTH];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub const AUTH: ConfigGroup<Product>;
///             const PEPPER_ROTATION: bool = ("pepper_rotation", || false);
///         }
///     }
/// }
/// fn main() {
///     let _ = product::auth::AUTH::keys::PEPPER_ROTATION.key();
/// }
/// ```
///
/// (the declaring module reaches it there:)
///
/// ```
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [auth::AUTH];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub const AUTH: ConfigGroup<Product>;
///             const PEPPER_ROTATION: bool = ("pepper_rotation", || false);
///         }
///         pub fn pepper_rotation_key() -> &'static str {
///             AUTH::keys::PEPPER_ROTATION.key()
///         }
///     }
/// }
/// fn main() {
///     let _ = product::auth::pepper_rotation_key();
/// }
/// ```
///
/// The code written in the declaration (a key's type, default and builder arguments) is part of
/// the group's declaration and so can make the group's token: the registry trusts the groups it
/// lists, as it trusts its own declaration.
#[macro_export]
macro_rules! define_config_group {
    (
        $(#[$attribute:meta])* $vis:vis const $name:ident: ConfigGroup<$marker:ty>;
        $(
            $(#[$key_attribute:meta])*
            $key_vis:vis const $key:ident: $setting:ty = ($stored:expr, $default:expr $(,)?)
                $(.$method:ident($($argument:expr),* $(,)?))*;
        )*
    ) => {
        // The token lives in a module named after the group, at the group's visibility, so the
        // registry can name it (`GROUP::GroupToken`). The keys and the group's declarations live
        // in a child module, `keys`, visible only to the declaring module: the token's private
        // field is visible there (and in no other code), so only this declaration makes a token
        // and mints keys with the grant, and the registry takes the group's declarations from the
        // same token it grants (`ConfigGroupDeclarations`). Each key is re-exported below at its
        // own visibility.
        #[doc(hidden)]
        #[expect(
            non_snake_case,
            reason = "named after the group's constant, so the registry finds the token by the \
                      group's path, and two groups in one module never clash"
        )]
        $vis mod $name {
            #[doc = concat!(
                "The token of [`", stringify!($name), "`]: the registry that lists the group ",
                "grants it, and only the group's declaration can make one."
            )]
            pub struct GroupToken(());

            pub(super) mod keys {
                use super::super::*;
                // The declarations below name the declaring scope's items through this glob; this
                // keeps it in use when they name none (`$name` is the token's module, seen from
                // there).
                const _: Option<$name::GroupToken> = None;

                $(
                    $(#[$key_attribute])*
                    pub const $key: $crate::system::ConfigKey<$setting, $marker> =
                        $crate::system::ConfigKey::__declare(
                            &super::GroupToken(()),
                            $stored,
                            $default,
                        );
                )*

                impl $crate::system::ConfigGroupDeclarations<$marker> for super::GroupToken {
                    const GROUP: $crate::system::ConfigGroup<$marker> =
                        $crate::system::ConfigGroup::__from_macro(
                            &[$($key.declaration()$(.$method($($argument),*))*),*],
                        );
                }
            }
        }
        $(#[$attribute])*
        $vis const $name: $crate::system::ConfigGroup<$marker> =
            <$name::GroupToken as $crate::system::ConfigGroupDeclarations<$marker>>::GROUP;
        // The registry reads the group through its token, so the constant is in use either way.
        const _: () = {
            let _ = &$name;
        };
        // Each key at its own visibility. A key the product reads only through its registry is in
        // use, as the group's declaration uses it.
        $(
            $key_vis use $name::keys::$key;
            const _: () = {
                let _ = &$key;
            };
        )*
    };
}

/// Compile-time validation used by [`define_config_registry!`]: every key of every listed group is
/// not blank, and no two keys, in one group or in two, are equal.
///
/// This is public only because exported macros expand in the caller's crate.
#[doc(hidden)]
pub const fn __assert_unique_config_definition_keys<R>(groups: &[system::ConfigGroup<R>]) {
    let mut group = 0;
    while group < groups.len() {
        let declarations = groups[group].declarations();
        let mut index = 0;
        while index < declarations.len() {
            let key = declarations[index].definition().key();
            assert!(
                !aster_forge_validation::text::is_blank(key),
                "config definition key cannot be empty"
            );

            // The rest of this group, then every later group.
            let mut other_group = group;
            let mut other = index + 1;
            while other_group < groups.len() {
                let others = groups[other_group].declarations();
                while other < others.len() {
                    assert!(
                        !const_str_eq(key, others[other].definition().key()),
                        "duplicate config definition key"
                    );
                    other += 1;
                }
                other_group += 1;
                other = 0;
            }
            index += 1;
        }
        group += 1;
    }
}

const fn const_str_eq(left: &str, right: &str) -> bool {
    let left_bytes = left.as_bytes();
    let right_bytes = right.as_bytes();
    if left_bytes.len() != right_bytes.len() {
        return false;
    }

    let mut index = 0;
    while index < left_bytes.len() {
        if left_bytes[index] != right_bytes[index] {
            return false;
        }
        index += 1;
    }
    true
}
