//! Static capability profiles: product support traits, sealed profiles, extension markers, and
//! the provider that enforces a profile before planning.

use std::marker::PhantomData;

use crate::discovery::extension::{DavExtensionPackage, DavExtensionSet};
use crate::ports::backend::{DavRandomWriteHandle, DavWriteSystem};

use super::error::DavCapabilityPlanError;
use super::snapshot::{DavCapabilitySnapshot, plan_declaration};
use super::{
    DavCapabilityDeclaration, DavLockingCapability, DavPartialPutCapability,
    DavPrivateUpdateRangeCapability,
};

/// Product implementation provides RFC 4918 class 1.
pub trait DavClass1Support: Send + Sync {}
/// Product implementation provides RFC 4918 class 2 locking.
pub trait DavClass2Support: DavClass1Support {}
/// Product implementation provides RFC 4918 class 3 revised semantics.
///
/// ```compile_fail,E0277
/// use aster_forge_webdav::discovery::capability::DavClass3Support;
/// struct MissingClassOne;
/// impl DavClass3Support for MissingClassOne {}
/// ```
pub trait DavClass3Support: DavClass1Support {}

/// Product implementation provides the complete RFC 3744 package.
pub trait DavAccessControlSupport: DavClass1Support {}
/// Product implementation provides RFC 3253 version-control.
pub trait DavVersionControlSupport: DavClass1Support {}
/// Product implementation provides the RFC 3253 checkout-in-place package.
pub trait DavCheckoutInPlaceSupport: DavVersionControlSupport {}
/// Product implementation provides the RFC 3253 version-history package.
pub trait DavVersionHistorySupport: DavVersionControlSupport {}
/// Complete workspace support includes checkout-in-place and version-history at compile time.
///
/// ```compile_fail,E0277
/// use aster_forge_webdav::discovery::capability::{
///     DavClass1Support, DavVersionControlSupport, DavWorkspaceSupport,
/// };
/// struct IncompleteWorkspace;
/// impl DavClass1Support for IncompleteWorkspace {}
/// impl DavVersionControlSupport for IncompleteWorkspace {}
/// impl DavWorkspaceSupport for IncompleteWorkspace {}
/// ```
pub trait DavWorkspaceSupport: DavCheckoutInPlaceSupport + DavVersionHistorySupport {}
/// Product implementation provides the RFC 3253 update package.
pub trait DavUpdateSupport: DavVersionControlSupport {}
/// Product implementation provides the RFC 3253 label package.
pub trait DavLabelSupport: DavVersionControlSupport {}
/// Product implementation provides the RFC 3253 working-resource package.
pub trait DavWorkingResourceSupport: DavVersionControlSupport {}
/// Product implementation provides the RFC 3253 merge package.
pub trait DavMergeSupport: DavVersionControlSupport {}
/// Product implementation provides the RFC 3253 baseline package.
pub trait DavBaselineSupport: DavVersionControlSupport {}
/// Product implementation provides the RFC 3253 activity package.
pub trait DavActivitySupport: DavVersionControlSupport {}
/// Product implementation provides the RFC 3253 version-controlled-collection package.
pub trait DavVersionControlledCollectionSupport: DavVersionControlSupport {}
/// Product implementation provides RFC 5323 DASL SEARCH.
pub trait DavSearchSupport: DavClass1Support {}
/// Product implementation provides RFC 4331 quota.
pub trait DavQuotaSupport: DavClass1Support {}
/// Product implementation provides RFC 6578 collection synchronization.
pub trait DavCollectionSyncSupport: DavClass1Support {}
/// Product implementation provides RFC 5689 extended MKCOL.
pub trait DavExtendedMkcolSupport: DavClass1Support {}
/// Product implementation provides RFC 5397 current-principal discovery.
pub trait DavCurrentPrincipalSupport: DavClass1Support {}
/// Product implementation provides RFC 3648 ordered collections.
pub trait DavOrderedCollectionsSupport: DavClass1Support {}
/// Product implementation provides RFC 4437 redirect references.
pub trait DavRedirectReferencesSupport: DavClass1Support {}
/// Product implementation provides RFC 5842 bindings.
pub trait DavBindingsSupport: DavClass1Support {}
/// Product implementation provides RFC 5995 POST-based member creation.
pub trait DavAddMemberSupport: DavClass1Support {}
/// Product implementation provides RFC 8144 Prefer handling.
pub trait DavPreferSupport: DavClass1Support {}

/// Product implementation provides RFC 9110 byte-range partial PUT, through the range write of
/// [`Self::Writes`].
pub trait DavPartialPutSupport: Send + Sync {
    /// The write port that runs the partial update; its
    /// [`RangeHandle`](crate::ports::backend::DavWriteSystem::RangeHandle) decides
    /// [`DavCapabilityProfile::RANGE_WRITES`].
    type Writes: DavWriteSystem;
}

/// Product implementation provides the sabre/dav `X-Update-Range` partial update, through the
/// range write of [`Self::Writes`].
pub trait DavPrivateUpdateRangeSupport: Send + Sync {
    /// The write port that runs the partial update, as for [`DavPartialPutSupport::Writes`].
    type Writes: DavWriteSystem;
}

mod sealed {
    pub trait Sealed {}
    pub trait ExtensionSealed {}
    pub trait Class1Profile<Provider: ?Sized> {}
}

/// Static maximum capability profile selected by a product provider.
pub trait DavCapabilityProfile<Provider: ?Sized>: sealed::Sealed {
    /// Whether the profile may advertise RFC 4918 compliance class 1.
    const CLASS1: bool;
    /// Whether the profile may advertise RFC 4918 class 2 write locking.
    const CLASS2: bool;
    /// Whether the profile may advertise RFC 4918 class 3 revised semantics.
    const CLASS3: bool;
    /// RFC extension packages the profile may advertise.
    const EXTENSIONS: DavExtensionSet;
    /// Whether the profile may advertise byte-range partial PUT.
    const PARTIAL_PUT: bool;
    /// Whether the profile may advertise the private `X-Update-Range` surface.
    const PRIVATE_UPDATE_RANGE: bool;
    /// Whether the write ports of the profile's partial updates implement the range write: false
    /// when one names a backend whose `RangeHandle` is
    /// [`DavNoRangeWrite`](crate::ports::backend::DavNoRangeWrite). Planning refuses such a
    /// declaration ([`DavCapabilityPlanError::PartialUpdateWithoutRangeWrite`]).
    const RANGE_WRITES: bool = true;
}

/// Static profile advertising no DAV compliance classes.
pub struct DavNonDavProfile;
/// Static profile advertising RFC 4918 class 1 only.
pub struct DavClass1Profile;
/// Static profile advertising RFC 4918 classes `1, 2`.
pub struct DavClass2Profile;
/// RFC 4918 classes `1, 3`, without class 2 locking.
pub struct DavClass3Profile;
/// RFC 4918 classes `1, 2, 3`.
pub struct DavClass2And3Profile;

impl sealed::Sealed for DavNonDavProfile {}
impl sealed::Sealed for DavClass1Profile {}
impl sealed::Sealed for DavClass2Profile {}
impl sealed::Sealed for DavClass3Profile {}
impl sealed::Sealed for DavClass2And3Profile {}

macro_rules! base_profile {
    ($profile:ty, $provider:path, $class1:expr, $class2:expr, $class3:expr) => {
        impl<Provider: $provider + ?Sized> DavCapabilityProfile<Provider> for $profile {
            const CLASS1: bool = $class1;
            const CLASS2: bool = $class2;
            const CLASS3: bool = $class3;
            const EXTENSIONS: DavExtensionSet = DavExtensionSet::empty();
            const PARTIAL_PUT: bool = false;
            const PRIVATE_UPDATE_RANGE: bool = false;
        }
    };
}

impl<Provider: ?Sized> DavCapabilityProfile<Provider> for DavNonDavProfile {
    const CLASS1: bool = false;
    const CLASS2: bool = false;
    const CLASS3: bool = false;
    const EXTENSIONS: DavExtensionSet = DavExtensionSet::empty();
    const PARTIAL_PUT: bool = false;
    const PRIVATE_UPDATE_RANGE: bool = false;
}
base_profile!(DavClass1Profile, DavClass1Support, true, false, false);
base_profile!(DavClass2Profile, DavClass2Support, true, true, false);
base_profile!(DavClass3Profile, DavClass3Support, true, false, true);

impl<Provider: DavClass1Support + ?Sized> sealed::Class1Profile<Provider> for DavClass1Profile {}
impl<Provider: DavClass2Support + ?Sized> sealed::Class1Profile<Provider> for DavClass2Profile {}
impl<Provider: DavClass3Support + ?Sized> sealed::Class1Profile<Provider> for DavClass3Profile {}

impl<Provider: DavClass2Support + DavClass3Support + ?Sized> DavCapabilityProfile<Provider>
    for DavClass2And3Profile
{
    const CLASS1: bool = true;
    const CLASS2: bool = true;
    const CLASS3: bool = true;
    const EXTENSIONS: DavExtensionSet = DavExtensionSet::empty();
    const PARTIAL_PUT: bool = false;
    const PRIVATE_UPDATE_RANGE: bool = false;
}

impl<Provider: DavClass2Support + DavClass3Support + ?Sized> sealed::Class1Profile<Provider>
    for DavClass2And3Profile
{
}

/// Adds one statically implemented RFC package to another profile.
pub struct DavWithExtension<Base, Extension>(PhantomData<fn() -> (Base, Extension)>);

impl<Base: sealed::Sealed, Extension> sealed::Sealed for DavWithExtension<Base, Extension> {}

/// Sealed link between a package marker and its product implementation trait.
pub trait DavExtensionMarker<Provider: ?Sized>: sealed::ExtensionSealed {
    /// Packages added on top of the base profile when `Provider` implements the linked support trait.
    const PACKAGES: DavExtensionSet;
}

macro_rules! extension_marker {
    ($marker:ident, $support:path, $package:ident $(, $required:ident)*) => {
        #[doc = concat!(
            "Sealed package marker for `",
            stringify!($package),
            "`, active when `Provider` implements ",
            stringify!($support),
            "."
        )]
        pub struct $marker;
        impl sealed::ExtensionSealed for $marker {}
        impl<Provider: $support + ?Sized> DavExtensionMarker<Provider> for $marker {
            const PACKAGES: DavExtensionSet = DavExtensionSet::from_packages(&[
                $(DavExtensionPackage::$required,)*
                DavExtensionPackage::$package,
            ]);
        }
    };
}

extension_marker!(
    DavAccessControlExtension,
    DavAccessControlSupport,
    AccessControl
);
extension_marker!(
    DavVersionControlExtension,
    DavVersionControlSupport,
    VersionControl
);
extension_marker!(
    DavCheckoutInPlaceExtension,
    DavCheckoutInPlaceSupport,
    CheckoutInPlace,
    VersionControl
);
extension_marker!(
    DavVersionHistoryExtension,
    DavVersionHistorySupport,
    VersionHistory,
    VersionControl
);
extension_marker!(
    DavWorkspaceExtension,
    DavWorkspaceSupport,
    Workspace,
    VersionControl,
    CheckoutInPlace,
    VersionHistory
);
extension_marker!(DavUpdateExtension, DavUpdateSupport, Update, VersionControl);
extension_marker!(DavLabelExtension, DavLabelSupport, Label, VersionControl);
extension_marker!(
    DavWorkingResourceExtension,
    DavWorkingResourceSupport,
    WorkingResource,
    VersionControl
);
extension_marker!(DavMergeExtension, DavMergeSupport, Merge, VersionControl);
extension_marker!(
    DavBaselineExtension,
    DavBaselineSupport,
    Baseline,
    VersionControl
);
extension_marker!(
    DavActivityExtension,
    DavActivitySupport,
    Activity,
    VersionControl
);
extension_marker!(
    DavVersionControlledCollectionExtension,
    DavVersionControlledCollectionSupport,
    VersionControlledCollection,
    VersionControl
);
extension_marker!(DavSearchExtension, DavSearchSupport, Search);
extension_marker!(DavQuotaExtension, DavQuotaSupport, Quota);
extension_marker!(
    DavCollectionSyncExtension,
    DavCollectionSyncSupport,
    CollectionSync
);
extension_marker!(
    DavExtendedMkcolExtension,
    DavExtendedMkcolSupport,
    ExtendedMkcol
);
extension_marker!(
    DavCurrentPrincipalExtension,
    DavCurrentPrincipalSupport,
    CurrentPrincipal
);
extension_marker!(
    DavOrderedCollectionsExtension,
    DavOrderedCollectionsSupport,
    OrderedCollections
);
extension_marker!(
    DavRedirectReferencesExtension,
    DavRedirectReferencesSupport,
    RedirectReferences
);
extension_marker!(DavBindingsExtension, DavBindingsSupport, Bindings);
extension_marker!(DavAddMemberExtension, DavAddMemberSupport, AddMember);
extension_marker!(DavPreferExtension, DavPreferSupport, Prefer);

impl<Provider, Base, Extension> DavCapabilityProfile<Provider> for DavWithExtension<Base, Extension>
where
    Provider: ?Sized,
    Base: DavCapabilityProfile<Provider> + sealed::Class1Profile<Provider>,
    Extension: DavExtensionMarker<Provider>,
{
    const CLASS1: bool = Base::CLASS1;
    const CLASS2: bool = Base::CLASS2;
    const CLASS3: bool = Base::CLASS3;
    const EXTENSIONS: DavExtensionSet = Base::EXTENSIONS.union(Extension::PACKAGES);
    const PARTIAL_PUT: bool = Base::PARTIAL_PUT;
    const PRIVATE_UPDATE_RANGE: bool = Base::PRIVATE_UPDATE_RANGE;
    const RANGE_WRITES: bool = Base::RANGE_WRITES;
}

impl<Provider, Base, Extension> sealed::Class1Profile<Provider>
    for DavWithExtension<Base, Extension>
where
    Provider: ?Sized,
    Base: sealed::Class1Profile<Provider>,
    Extension: DavExtensionMarker<Provider>,
{
}

/// Builds a readable aggregate profile without a runtime registry.
///
/// Selecting a package without its implementation marker is a compile-time error:
///
/// ```compile_fail,E0277
/// use aster_forge_webdav::dav_capability_profile;
/// use aster_forge_webdav::discovery::capability::{
///     DavCapabilityProvider, DavClass1Profile, DavClass1Support, DavQuotaExtension,
/// };
/// struct MissingQuotaImplementation;
/// impl DavClass1Support for MissingQuotaImplementation {}
/// impl DavCapabilityProvider for MissingQuotaImplementation {
///     type Profile = dav_capability_profile!(DavClass1Profile; DavQuotaExtension);
/// }
/// ```
///
/// An RFC package also cannot be attached to a non-Class-1 base profile:
///
/// ```compile_fail,E0277
/// use aster_forge_webdav::dav_capability_profile;
/// use aster_forge_webdav::discovery::capability::{
///     DavCapabilityProvider, DavClass1Support, DavNonDavProfile, DavQuotaExtension,
///     DavQuotaSupport,
/// };
/// struct InvalidBase;
/// impl DavClass1Support for InvalidBase {}
/// impl DavQuotaSupport for InvalidBase {}
/// impl DavCapabilityProvider for InvalidBase {
///     type Profile = dav_capability_profile!(DavNonDavProfile; DavQuotaExtension);
/// }
/// ```
#[macro_export]
macro_rules! dav_capability_profile {
    ($base:ty $(,)?) => { $base };
    ($base:ty; $extension:ty $(,)?) => {
        $crate::discovery::capability::DavWithExtension<$base, $extension>
    };
    ($base:ty; $extension:ty, $($remaining:ty),+ $(,)?) => {
        $crate::dav_capability_profile!(
            $crate::discovery::capability::DavWithExtension<$base, $extension>;
            $($remaining),+
        )
    };
}

/// Profile wrapper that adds RFC 9110 byte-range partial PUT on top of `Base`.
pub struct DavWithPartialPut<Base>(PhantomData<fn() -> Base>);

/// Profile wrapper that adds the private `X-Update-Range` surface on top of `Base`.
pub struct DavWithPrivateUpdateRange<Base>(PhantomData<fn() -> Base>);

impl<Provider: ?Sized, Base: sealed::Class1Profile<Provider>> sealed::Class1Profile<Provider>
    for DavWithPartialPut<Base>
{
}

impl<Provider: ?Sized, Base: sealed::Class1Profile<Provider>> sealed::Class1Profile<Provider>
    for DavWithPrivateUpdateRange<Base>
{
}

impl<Base: sealed::Sealed> sealed::Sealed for DavWithPartialPut<Base> {}

impl<Base: sealed::Sealed> sealed::Sealed for DavWithPrivateUpdateRange<Base> {}

macro_rules! write_profile {
    ($wrapper:ident, $support:path, $partial:expr, $private:expr, $range:ty) => {
        impl<Provider, Base> DavCapabilityProfile<Provider> for $wrapper<Base>
        where
            Provider: $support + ?Sized,
            Base: DavCapabilityProfile<Provider>,
        {
            const CLASS1: bool = Base::CLASS1;
            const CLASS2: bool = Base::CLASS2;
            const CLASS3: bool = Base::CLASS3;
            const EXTENSIONS: DavExtensionSet = Base::EXTENSIONS;
            const PARTIAL_PUT: bool = $partial || Base::PARTIAL_PUT;
            const PRIVATE_UPDATE_RANGE: bool = $private || Base::PRIVATE_UPDATE_RANGE;
            const RANGE_WRITES: bool =
                <$range as RangeWrites<Provider>>::RANGE_WRITES && Base::RANGE_WRITES;
        }
    };
}

/// Whether the write port a wrapper's support trait names implements the range write.
trait RangeWrites<Provider: ?Sized> {
    const RANGE_WRITES: bool;
}

/// The partial PUT's write port.
struct PartialPutWrites;
/// The `X-Update-Range` PATCH's write port.
struct UpdateRangeWrites;
impl<Provider: DavPartialPutSupport + ?Sized> RangeWrites<Provider> for PartialPutWrites {
    const RANGE_WRITES: bool =
        <<Provider::Writes as DavWriteSystem>::RangeHandle as DavRandomWriteHandle>::IMPLEMENTED;
}

impl<Provider: DavPrivateUpdateRangeSupport + ?Sized> RangeWrites<Provider> for UpdateRangeWrites {
    const RANGE_WRITES: bool =
        <<Provider::Writes as DavWriteSystem>::RangeHandle as DavRandomWriteHandle>::IMPLEMENTED;
}

write_profile!(
    DavWithPartialPut,
    DavPartialPutSupport,
    true,
    false,
    PartialPutWrites
);

write_profile!(
    DavWithPrivateUpdateRange,
    DavPrivateUpdateRangeSupport,
    false,
    true,
    UpdateRangeWrites
);

/// A product's static capability profile: the compile-time maximum its declarations may
/// advertise.
///
/// The support traits ([`DavClass2Support`], [`DavQuotaSupport`], …) are implemented by the
/// provider type, so a profile that names an RFC package the product does not implement does not
/// compile. [`plan_capabilities`] checks every declaration against it.
pub trait DavCapabilityProvider: Send + Sync {
    /// Static maximum capability profile this provider may advertise.
    type Profile: DavCapabilityProfile<Self>;
}

/// Plans a capability snapshot from a product's runtime declaration: the one entry, so no
/// declaration bypasses the provider's static profile.
///
/// The declaration is checked against `Provider::Profile` first (compliance classes, RFC
/// packages, partial updates and their range write), then against the protocol rules of each
/// capability.
///
/// # Errors
///
/// [`DavCapabilityPlanError`] when the declaration exceeds the profile or breaks a capability rule.
/// A product's declarations are a finite function of its configuration and the resource kind, so
/// a refusal is a product bug: [`validate_capabilities`] finds it at startup, and a request that
/// meets one anyway answers 500
/// ([`capability_plan_error_response`](crate::wire::response::capability_plan_error_response)).
pub fn plan_capabilities<Provider: DavCapabilityProvider>(
    declaration: DavCapabilityDeclaration,
) -> Result<DavCapabilitySnapshot, DavCapabilityPlanError> {
    if declaration.compliance.class1 && !Provider::Profile::CLASS1 {
        return Err(DavCapabilityPlanError::Class1ExceedsProfile);
    }
    if declaration.locking == DavLockingCapability::Class2 && !Provider::Profile::CLASS2 {
        return Err(DavCapabilityPlanError::Class2ExceedsProfile);
    }
    if declaration.compliance.class3 && !Provider::Profile::CLASS3 {
        return Err(DavCapabilityPlanError::Class3ExceedsProfile);
    }
    for package in declaration.extensions.iter() {
        if !Provider::Profile::EXTENSIONS.contains(package) {
            return Err(DavCapabilityPlanError::ExtensionExceedsProfile { package });
        }
    }
    if declaration.writes.partial_put != DavPartialPutCapability::Disabled
        && !Provider::Profile::PARTIAL_PUT
    {
        return Err(DavCapabilityPlanError::PartialPutExceedsProfile);
    }

    if declaration.writes.private_update_range != DavPrivateUpdateRangeCapability::Disabled
        && !Provider::Profile::PRIVATE_UPDATE_RANGE
    {
        return Err(DavCapabilityPlanError::PrivateUpdateRangeExceedsProfile);
    }
    // Fail fast: a partial update the backend cannot write is refused when it is declared, not
    // answered with an error by every request that uses it.
    if (declaration.writes.partial_put != DavPartialPutCapability::Disabled
        || declaration.writes.private_update_range != DavPrivateUpdateRangeCapability::Disabled)
        && !Provider::Profile::RANGE_WRITES
    {
        return Err(DavCapabilityPlanError::PartialUpdateWithoutRangeWrite);
    }
    plan_declaration(declaration)
}

/// Plans every declaration a product can produce, so a refused one stops startup (or a
/// configuration reload) instead of answering 500 to the requests that meet it.
///
/// A product's declarations are a finite function of its configuration and the resource kind:
/// call this with each of them at startup and on every reload, and refuse to start or to apply
/// the new configuration on an error.
///
/// # Errors
///
/// The first refused declaration's [`DavCapabilityPlanError`].
pub fn validate_capabilities<Provider: DavCapabilityProvider>(
    declarations: impl IntoIterator<Item = DavCapabilityDeclaration>,
) -> Result<(), DavCapabilityPlanError> {
    for declaration in declarations {
        plan_capabilities::<Provider>(declaration)?;
    }
    Ok(())
}
