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
/// A group belongs to the registry its header names, so listing it in another registry does not
/// compile either:
///
/// ```compile_fail,E0308
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [Auth];
/// }
/// aster_forge_config::define_config_registry! {
///     pub static OTHER_REGISTRY: ConfigRegistry<Other> = [Auth];
/// }
/// aster_forge_config::define_config_group! {
///     pub group Auth: ConfigGroup<Product>;
///     pub const SIGNUP_OPEN: bool = ("signup_open", || false);
/// }
/// # fn main() {}
/// ```
///
/// (each registry listing a group of its own compiles:)
///
/// ```
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [Auth];
/// }
/// aster_forge_config::define_config_registry! {
///     pub static OTHER_REGISTRY: ConfigRegistry<Other> = [OtherAuth];
/// }
/// aster_forge_config::define_config_group! {
///     pub group Auth: ConfigGroup<Product>;
///     pub const SIGNUP_OPEN: bool = ("signup_open", || false);
/// }
/// aster_forge_config::define_config_group! {
///     pub group OtherAuth: ConfigGroup<Other>;
///     pub const OTHER_SIGNUP_OPEN: bool = ("signup_open", || false);
/// }
/// # fn main() {}
/// ```
///
/// The trait guards against these mistakes, not against deliberate misuse: only
/// `define_config_registry!` implements it.
#[diagnostic::on_unimplemented(
    message = "the registry of `{R}` does not list the config group `{Self}`",
    label = "not listed by the registry of `{R}`",
    note = "list the group in the registry's `define_config_registry!`: \
            `static REGISTRY: ConfigRegistry<{R}> = [path::to::Group, ..];`",
    note = "only `define_config_registry!` implements this trait; do not implement it by hand"
)]
pub trait ConfigGroup<R> {}
