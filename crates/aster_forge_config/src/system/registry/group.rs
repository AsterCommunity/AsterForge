//! That a registry lists a group: [`ConfigGroup`].

/// That the registry of the marker `R` lists the group `Self`, declared by
/// [`define_config_group!`](crate::define_config_group).
/// [`define_config_registry!`](crate::define_config_registry) implements it for each group it
/// lists, and every key of a group requires it, so a group the registry forgot to list does not
/// compile (its keys would otherwise read their defaults forever, as the registry neither seeds
/// nor accepts them):
///
/// ```compile_fail,E0277
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub group Auth: ConfigGroup<Product>;
///             pub const SIGNUP_OPEN: bool = ("signup_open", || false);
///         }
///     }
/// }
/// # fn main() {}
/// ```
///
/// (listed, the same group compiles:)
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
///             pub const SIGNUP_OPEN: bool = ("signup_open", || false);
///         }
///     }
/// }
/// # fn main() {}
/// ```
///
/// The trait guards against that mistake, not against deliberate misuse: only the macros
/// implement it.
#[diagnostic::on_unimplemented(
    message = "the registry of `{R}` does not list the config group `{Self}`",
    label = "not listed by the registry of `{R}`",
    note = "list the group in the registry's `define_config_registry!`: \
            `static REGISTRY: ConfigRegistry<{R}> = [path::to::Group, ..];`"
)]
pub trait ConfigGroup<R> {}
