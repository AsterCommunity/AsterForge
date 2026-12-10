//! A registry's settings, declared by domain: [`ConfigGroup`], and the grant that lets a group mint
//! keys of its registry ([`ConfigGroupMember`]).

use std::marker::PhantomData;

use super::ConfigDeclaration;

/// The settings one [`define_config_group!`](crate::define_config_group) declares for the
/// registry of the marker `R`: a domain module's share of the registry, which the registry's
/// [`define_config_registry!`](crate::define_config_registry) lists. Only that declaration can
/// build one, and only for a registry that lists it.
pub struct ConfigGroup<R: 'static> {
    declarations: &'static [ConfigDeclaration<R>],
}

impl<R: 'static> ConfigGroup<R> {
    /// The group [`define_config_group!`](crate::define_config_group) builds. Public only because
    /// exported macros expand in the caller's crate; call the macro. It takes the group's token,
    /// which only the macro's output can make, and the token must be granted by the registry of
    /// `R` ([`ConfigGroupMember`]).
    #[doc(hidden)]
    #[must_use]
    pub const fn __from_macro<G: ConfigGroupMember<R>>(
        _token: &G,
        declarations: &'static [ConfigDeclaration<R>],
    ) -> Self {
        GroupGrant::confirm(G::GRANT);
        Self::of(declarations)
    }

    /// The group of `declarations`, for this crate's tests of the registry itself.
    pub(crate) const fn of(declarations: &'static [ConfigDeclaration<R>]) -> Self {
        Self { declarations }
    }

    /// The group's declarations, in declaration order.
    pub(crate) const fn declarations(&self) -> &'static [ConfigDeclaration<R>] {
        self.declarations
    }
}

impl<R: 'static> Clone for ConfigGroup<R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R: 'static> Copy for ConfigGroup<R> {}

impl<R: 'static> std::fmt::Debug for ConfigGroup<R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigGroup")
            .field("declarations", &self.declarations)
            .finish()
    }
}

/// That the registry of the marker `R` lists the group whose token is `Self`: what a group needs
/// to mint a key ([`ConfigKey<T, R>`](crate::system::ConfigKey)) or to be a [`ConfigGroup<R>`].
///
/// [`define_config_registry!`](crate::define_config_registry) implements it for the token of each
/// group it lists, and no other code can: [`Self::GRANT`] is a [`GroupGrant<R, Self>`], made only
/// from a value of `R`, and only the registry's declaration can make one (the marker's field is
/// private to the module that macro generates). [`define_config_group!`](crate::define_config_group)
/// makes the token the same way, so no code but the group's declaration holds one. A key of `R`
/// therefore needs both declarations: the registry's grant and the group's token.
///
/// A group its registry does not list mints nothing:
///
/// ```compile_fail,E0277
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [];
///     }
///     pub mod auth {
///         use super::Product;
///         aster_forge_config::define_config_group! {
///             pub const AUTH: ConfigGroup<Product>;
///             pub const SIGNUP_OPEN: bool = ("signup_open", || false);
///         }
///     }
/// }
/// fn main() {
///     let _ = product::auth::SIGNUP_OPEN.key();
/// }
/// ```
///
/// The same group, listed, compiles:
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
///             pub const SIGNUP_OPEN: bool = ("signup_open", || false);
///         }
///     }
/// }
/// fn main() {
///     let _ = product::auth::SIGNUP_OPEN.key();
/// }
/// ```
///
/// Nor can other code grant itself, in this crate or any other. Making a grant takes a value of
/// the marker:
///
/// ```compile_fail,E0423
/// use aster_forge_config::system::{ConfigGroupMember, GroupGrant};
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [];
/// }
/// struct Shadow;
/// impl ConfigGroupMember<Product> for Shadow {
///     const GRANT: GroupGrant<Product, Self> = GroupGrant::__grant(&Product(()));
/// }
/// # fn main() {}
/// ```
///
/// (a marker of one's own grants, so the marker is what fails above:)
///
/// ```
/// use aster_forge_config::system::{ConfigGroupMember, GroupGrant};
/// struct Mine;
/// struct Shadow;
/// impl ConfigGroupMember<Mine> for Shadow {
///     const GRANT: GroupGrant<Mine, Self> = GroupGrant::__grant(&Mine);
/// }
/// # fn main() {}
/// ```
///
/// A listed group's grant names that group's token, so it is not another type's grant:
///
/// ```compile_fail,E0308
/// use aster_forge_config::system::{ConfigGroupMember, GroupGrant};
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [AUTH];
/// }
/// aster_forge_config::define_config_group! {
///     pub const AUTH: ConfigGroup<Product>;
///     pub const SIGNUP_OPEN: bool = ("signup_open", || false);
/// }
/// struct Shadow;
/// impl ConfigGroupMember<Product> for Shadow {
///     const GRANT: GroupGrant<Product, Self> = <AUTH::GroupToken as ConfigGroupMember<Product>>::GRANT;
/// }
/// # fn main() {}
/// ```
///
/// (it is that token's grant:)
///
/// ```
/// use aster_forge_config::system::{ConfigGroupMember, GroupGrant};
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [AUTH];
/// }
/// aster_forge_config::define_config_group! {
///     pub const AUTH: ConfigGroup<Product>;
///     pub const SIGNUP_OPEN: bool = ("signup_open", || false);
/// }
/// const COPIED: GroupGrant<Product, AUTH::GroupToken> =
///     <AUTH::GroupToken as ConfigGroupMember<Product>>::GRANT;
/// # fn main() {}
/// ```
///
/// And a grant that never makes its value (a `panic!`, a `loop {}`) mints nothing either: a key
/// and a group read the grant when they are built, so building one fails to compile:
///
/// ```compile_fail,E0080
/// use aster_forge_config::system::{ConfigGroupMember, ConfigKey, GroupGrant};
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [];
/// }
/// struct Shadow;
/// impl ConfigGroupMember<Product> for Shadow {
///     const GRANT: GroupGrant<Product, Self> = panic!("no grant");
/// }
/// const SHADOW: ConfigKey<String, Product> = ConfigKey::__declare(&Shadow, "x", String::new);
/// fn main() {
///     let _ = SHADOW.key();
/// }
/// ```
///
/// (with a grant of its own marker, the same key compiles:)
///
/// ```
/// use aster_forge_config::system::{ConfigGroupMember, ConfigKey, GroupGrant};
/// struct Mine;
/// struct Shadow;
/// impl ConfigGroupMember<Mine> for Shadow {
///     const GRANT: GroupGrant<Mine, Self> = GroupGrant::__grant(&Mine);
/// }
/// const SHADOW: ConfigKey<String, Mine> = ConfigKey::__declare(&Shadow, "x", String::new);
/// fn main() {
///     let _ = SHADOW.key();
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "the registry of `{R}` does not list the config group of `{Self}`",
    label = "not listed by the registry of `{R}`",
    note = "list the group in the registry's `define_config_registry!`: \
            `static REGISTRY: ConfigRegistry<{R}> = [path::to::GROUP, ..];`"
)]
pub trait ConfigGroupMember<R>: Sized {
    /// The registry's grant: made only from a value of `R`, which only the registry's declaration
    /// can make.
    const GRANT: GroupGrant<R, Self>;
}

/// What [`ConfigGroupMember::GRANT`] holds: the grant of the registry of the marker `R` to the
/// group whose token is `G`. Made only from a value of `R`, so only the registry's declaration
/// makes one, and only for the groups it lists.
pub struct GroupGrant<R, G>(PhantomData<fn() -> (R, G)>);

impl<R, G> GroupGrant<R, G> {
    /// The grant [`define_config_registry!`](crate::define_config_registry) makes for each group
    /// it lists. Public only because exported macros expand in the caller's crate; call the
    /// macro. It takes a marker value, which only the registry's declaration can make.
    #[doc(hidden)]
    #[must_use]
    pub const fn __grant(_marker: &R) -> Self {
        Self(PhantomData)
    }

    /// Takes the grant and does nothing with it: a key or a group passes the grant it was given,
    /// so the grant is evaluated when the key or the group is built, and one that never makes its
    /// value (a `panic!` in a forged implementation) fails to compile.
    pub(crate) const fn confirm(_grant: Self) {}
}

impl<R, G> std::fmt::Debug for GroupGrant<R, G> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("GroupGrant").finish()
    }
}
