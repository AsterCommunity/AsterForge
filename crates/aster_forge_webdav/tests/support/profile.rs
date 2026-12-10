//! A provider whose static profile allows every capability, so a test plans any declaration
//! through the one checked entry, `plan_capabilities::<Unlimited>(..)`, and sees only the
//! protocol rules of each capability.

use aster_forge_webdav::dav_capability_profile;
use aster_forge_webdav::discovery::capability::{
    DavAccessControlExtension, DavAccessControlSupport, DavActivityExtension, DavActivitySupport,
    DavAddMemberExtension, DavAddMemberSupport, DavBaselineExtension, DavBaselineSupport,
    DavBindingsExtension, DavBindingsSupport, DavCapabilityProvider, DavCheckoutInPlaceExtension,
    DavCheckoutInPlaceSupport, DavClass1Support, DavClass2And3Profile, DavClass2Support,
    DavClass3Support, DavCollectionSyncExtension, DavCollectionSyncSupport,
    DavCurrentPrincipalExtension, DavCurrentPrincipalSupport, DavExtendedMkcolExtension,
    DavExtendedMkcolSupport, DavLabelExtension, DavLabelSupport, DavMergeExtension,
    DavMergeSupport, DavOrderedCollectionsExtension, DavOrderedCollectionsSupport,
    DavPartialPutSupport, DavPreferExtension, DavPreferSupport, DavPrivateUpdateRangeSupport,
    DavQuotaExtension, DavQuotaSupport, DavRedirectReferencesExtension,
    DavRedirectReferencesSupport, DavSearchExtension, DavSearchSupport, DavUpdateExtension,
    DavUpdateSupport, DavVersionControlExtension, DavVersionControlSupport,
    DavVersionControlledCollectionExtension, DavVersionControlledCollectionSupport,
    DavVersionHistoryExtension, DavVersionHistorySupport, DavWithPartialPut,
    DavWithPrivateUpdateRange, DavWorkingResourceExtension, DavWorkingResourceSupport,
    DavWorkspaceExtension, DavWorkspaceSupport,
};

use super::memory::Memory;

/// Implements every support trait; its range writes are the memory backend's.
pub struct Unlimited;

impl DavClass1Support for Unlimited {}
impl DavClass2Support for Unlimited {}
impl DavClass3Support for Unlimited {}
impl DavAccessControlSupport for Unlimited {}
impl DavVersionControlSupport for Unlimited {}
impl DavCheckoutInPlaceSupport for Unlimited {}
impl DavVersionHistorySupport for Unlimited {}
impl DavWorkspaceSupport for Unlimited {}
impl DavUpdateSupport for Unlimited {}
impl DavLabelSupport for Unlimited {}
impl DavWorkingResourceSupport for Unlimited {}
impl DavMergeSupport for Unlimited {}
impl DavBaselineSupport for Unlimited {}
impl DavActivitySupport for Unlimited {}
impl DavVersionControlledCollectionSupport for Unlimited {}
impl DavSearchSupport for Unlimited {}
impl DavQuotaSupport for Unlimited {}
impl DavCollectionSyncSupport for Unlimited {}
impl DavExtendedMkcolSupport for Unlimited {}
impl DavCurrentPrincipalSupport for Unlimited {}
impl DavOrderedCollectionsSupport for Unlimited {}
impl DavRedirectReferencesSupport for Unlimited {}
impl DavBindingsSupport for Unlimited {}
impl DavAddMemberSupport for Unlimited {}
impl DavPreferSupport for Unlimited {}

impl DavPartialPutSupport for Unlimited {
    type Writes = Memory;
}

impl DavPrivateUpdateRangeSupport for Unlimited {
    type Writes = Memory;
}

impl DavCapabilityProvider for Unlimited {
    type Profile = DavWithPrivateUpdateRange<
        DavWithPartialPut<
            dav_capability_profile!(
                DavClass2And3Profile;
                DavAccessControlExtension,
                DavVersionControlExtension,
                DavCheckoutInPlaceExtension,
                DavVersionHistoryExtension,
                DavWorkspaceExtension,
                DavUpdateExtension,
                DavLabelExtension,
                DavWorkingResourceExtension,
                DavMergeExtension,
                DavBaselineExtension,
                DavActivityExtension,
                DavVersionControlledCollectionExtension,
                DavSearchExtension,
                DavQuotaExtension,
                DavCollectionSyncExtension,
                DavExtendedMkcolExtension,
                DavCurrentPrincipalExtension,
                DavOrderedCollectionsExtension,
                DavRedirectReferencesExtension,
                DavBindingsExtension,
                DavAddMemberExtension,
                DavPreferExtension,
            ),
        >,
    >;
}
