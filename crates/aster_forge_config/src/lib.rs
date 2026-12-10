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
/// Declares a registry's settings and builds the static [`ConfigRegistry`](system::ConfigRegistry)
/// over them: the only way to make a [`ConfigKey`](system::ConfigKey) and the only way to build a
/// registry (#613).
///
/// `pub static CONFIG_REGISTRY: ConfigRegistry<Product>;` declares the registry and its marker
/// type `Product`, a zero-sized type whose field is private to a module the macro generates. Each
/// setting is then a constant: its name, its type, then its stored key and its default, then its
/// definition's builder methods ([`ConfigDeclaration`](system::ConfigDeclaration)). The macro
/// declares `pub const SITE_NAME: ConfigKey<String, Product>` and the registry's definition of
/// it.
///
/// The marker binds a key to its registry: a key reads only `ConfigValueLookup<Product>`, the
/// cache and snapshots of that registry (`SyncRuntimeConfig<Product>`,
/// `SyncConfigSnapshot<Product>`), so a setting has one read path,
/// [`ConfigKey::read`](system::ConfigKey::read), as the type its registry declares. A product
/// names its cache with one alias, `type RuntimeConfig = SyncRuntimeConfig<Product>;`. Duplicate
/// keys and keys that are empty or only whitespace do not compile.
///
/// ```
/// use aster_forge_config::system::{ConfigVisibility, MultilineText, SyncRuntimeConfig};
/// use aster_forge_utils::setting::Switch;
///
/// aster_forge_config::define_config_registry! {
///     /// The product's settings.
///     pub static CONFIG_REGISTRY: ConfigRegistry<Product>;
///
///     /// The site's name.
///     pub const SITE_NAME: String = ("site_name", String::new)
///         .in_category("site")
///         .visible_to(ConfigVisibility::Public);
///     pub const SIGNUP_OPEN: Switch = ("signup_open", || Switch::from(false));
///     pub const FOOTER: MultilineText = ("footer", MultilineText::default);
/// }
/// type RuntimeConfig = SyncRuntimeConfig<Product>;
///
/// # fn main() {
/// let cache: std::sync::Arc<RuntimeConfig> =
///     RuntimeConfig::load_at_startup(Vec::new()).into_config();
/// assert!(CONFIG_REGISTRY.contains_key("site_name"));
/// assert_eq!(SITE_NAME.read(&*cache).unwrap(), "");
/// # }
/// ```
///
/// Declare a registry at module level, as a product does: the macro puts the marker, the keys
/// and the registry in a module of their own, which reaches the declaring module's items through
/// `use super::*` and so cannot see the items of a function body around it.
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
/// Neither does a duplicate key, nor an empty or whitespace-only one:
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product>;
///     const SETTING: String = ("duplicate", String::new);
///     const OTHER: bool = ("duplicate", || false);
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0080
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product>;
///     const SETTING: String = (" \u{3000}", String::new);
/// }
/// # fn main() {}
/// ```
#[macro_export]
macro_rules! define_config_registry {
    (
        $(#[$attribute:meta])* $vis:vis static $name:ident: ConfigRegistry<$marker:ident>;
        $(
            $(#[$key_attribute:meta])*
            $key_vis:vis const $key:ident: $setting:ty = ($stored:expr, $default:expr $(,)?)
                $(.$method:ident($($argument:expr),* $(,)?))*;
        )*
    ) => {
        // The marker, its keys and its registry live in a module of their own, the only place the
        // marker's private field is visible: no other code, in this module or any other, can make
        // a marker value, so none can mint a key or a registry of it. Re-exported below.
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
                $(#[$key_attribute])*
                pub const $key: $crate::system::ConfigKey<$setting, $marker> =
                    $crate::system::ConfigKey::__declare(&$marker(()), $stored, $default);
            )*
            $(#[$attribute])*
            pub static $name: $crate::system::ConfigRegistry<$marker> = {
                const DECLARATIONS: &[$crate::system::ConfigDeclaration<$marker>] =
                    &[$($key.declaration()$(.$method($($argument),*))*),*];
                const _: () = $crate::__assert_unique_config_definition_keys(DECLARATIONS);
                $crate::system::ConfigRegistry::__from_macro(&$marker(()), DECLARATIONS)
            };
        }
        // The marker and the registry, at the registry's visibility (a glob, in use as soon as either
        // is); each key at its own. A key the product reads only through its registry is in use,
        // as the registry declaration uses it.
        $vis use $name::*;
        $(
            $key_vis use $name::$key;
            const _: () = {
                let _ = &$key;
            };
        )*
    };
}

/// Compile-time validation used by [`define_config_registry!`].
///
/// This is public only because exported macros expand in the caller's crate.
#[doc(hidden)]
pub const fn __assert_unique_config_definition_keys<R>(
    declarations: &[system::ConfigDeclaration<R>],
) {
    let mut index = 0;
    while index < declarations.len() {
        let key = declarations[index].definition().key();
        assert!(!is_blank(key), "config definition key cannot be empty");

        let mut other = index + 1;
        while other < declarations.len() {
            assert!(
                !const_str_eq(key, declarations[other].definition().key()),
                "duplicate config definition key"
            );
            other += 1;
        }
        index += 1;
    }
}

/// Whether `key` is empty or only whitespace (`str::trim` would leave nothing), in const.
const fn is_blank(key: &str) -> bool {
    let bytes = key.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        // `key` is UTF-8: decode one scalar value from its lead byte and continuation bytes.
        let lead = bytes[index] as u32;
        let (width, mut scalar) = match lead {
            0x00..=0x7f => (1, lead),
            0xc0..=0xdf => (2, lead & 0x1f),
            0xe0..=0xef => (3, lead & 0x0f),
            _ => (4, lead & 0x07),
        };
        let mut continuation = 1;
        while continuation < width {
            scalar = (scalar << 6) | (bytes[index + continuation] as u32 & 0x3f);
            continuation += 1;
        }
        match char::from_u32(scalar) {
            Some(character) if character.is_whitespace() => index += width,
            _ => return false,
        }
    }
    true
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
