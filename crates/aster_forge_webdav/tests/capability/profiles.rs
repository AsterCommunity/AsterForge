//! Static capability profiles and providers that declare above them.

use super::*;

struct CompleteProvider;

impl DavClass1Support for CompleteProvider {}

impl DavClass3Support for CompleteProvider {}

impl DavVersionControlSupport for CompleteProvider {}

impl DavSearchSupport for CompleteProvider {}

impl DavQuotaSupport for CompleteProvider {}

impl DavCollectionSyncSupport for CompleteProvider {}

impl DavPreferSupport for CompleteProvider {}

impl DavCapabilityProvider for CompleteProvider {
    type Profile = dav_capability_profile!(
        DavClass3Profile;
        DavVersionControlExtension,
        DavSearchExtension,
        DavQuotaExtension,
        DavCollectionSyncExtension,
        DavPreferExtension
    );

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        let mut declaration = declaration(
            DavResourceState::Collection,
            &[
                DavMethod::Options,
                DavMethod::Propfind,
                DavMethod::Report,
                DavMethod::Search,
            ],
        );
        declaration.compliance.class3 = true;
        declaration.extensions = DavExtensionSet::from_packages(&[
            DavExtensionPackage::VersionControl,
            DavExtensionPackage::Search,
            DavExtensionPackage::Quota,
            DavExtensionPackage::CollectionSync,
            DavExtensionPackage::Prefer,
        ]);
        declaration.versioning = DavVersioningCapabilities {
            state: DavVersioningState::CheckedIn,
            ..DavVersioningCapabilities::default()
        };
        declaration.search = DavSearchCapabilities {
            grammars: &[DavSearchGrammar::BASICSEARCH],
        };
        if context.principal.as_deref() == Some("minimal") {
            declaration.extensions = DavExtensionSet::from_packages(&[
                DavExtensionPackage::Quota,
                DavExtensionPackage::Prefer,
            ]);
            declaration.methods =
                DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]);
            declaration.search = DavSearchCapabilities::default();
            declaration.versioning = DavVersioningCapabilities::default();
        }
        std::future::ready(Ok(declaration))
    }
}

#[test]
fn aggregate_profile_compiles_from_marker_traits_and_runtime_can_select_a_subset() {
    let target = DavCapabilityTarget::new(DavPath::new("/").expect("path"), true);
    let complete = futures::executor::block_on(plan_capabilities_with_provider(
        &CompleteProvider,
        &target,
        &DavCapabilityContext::default(),
    ))
    .expect("complete profile");
    assert_eq!(
        complete.dav_header().expect("DAV header"),
        "1, 3, version-control"
    );
    assert_eq!(complete.preferences(), DavPreferenceSet::all());

    let subset = futures::executor::block_on(plan_capabilities_with_provider(
        &CompleteProvider,
        &target,
        &DavCapabilityContext {
            principal: Some("minimal".to_owned()),
        },
    ))
    .expect("runtime subset");
    assert!(subset.supports_extension(DavExtensionPackage::Quota));
    assert!(!subset.supports_extension(DavExtensionPackage::Search));
}

struct WorkspaceProvider;

impl DavClass1Support for WorkspaceProvider {}

impl DavVersionControlSupport for WorkspaceProvider {}

impl DavCheckoutInPlaceSupport for WorkspaceProvider {}

impl DavVersionHistorySupport for WorkspaceProvider {}

impl DavWorkspaceSupport for WorkspaceProvider {}

impl DavCapabilityProvider for WorkspaceProvider {
    type Profile = dav_capability_profile!(DavClass1Profile; DavWorkspaceExtension);

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        _context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        let mut declaration = declaration(DavResourceState::Collection, &[DavMethod::Options]);
        declaration.extensions = DavExtensionSet::from_packages(&[
            DavExtensionPackage::VersionControl,
            DavExtensionPackage::CheckoutInPlace,
            DavExtensionPackage::VersionHistory,
            DavExtensionPackage::Workspace,
        ]);
        declaration.versioning = DavVersioningCapabilities {
            state: DavVersioningState::CheckedIn,
            ..DavVersioningCapabilities::default()
        };
        std::future::ready(Ok(declaration))
    }
}

#[test]
fn workspace_marker_includes_all_rfc_prerequisite_packages_in_the_static_profile() {
    let snapshot = futures::executor::block_on(plan_capabilities_with_provider(
        &WorkspaceProvider,
        &DavCapabilityTarget::new(DavPath::new("/workspace").expect("path"), false),
        &DavCapabilityContext::default(),
    ))
    .expect("workspace profile and declaration");

    for package in [
        DavExtensionPackage::VersionControl,
        DavExtensionPackage::CheckoutInPlace,
        DavExtensionPackage::VersionHistory,
        DavExtensionPackage::Workspace,
    ] {
        assert!(snapshot.supports_extension(package), "package: {package:?}");
    }
}

struct Class1DeclaringQuota;

impl DavClass1Support for Class1DeclaringQuota {}

impl DavCapabilityProvider for Class1DeclaringQuota {
    type Profile = DavClass1Profile;

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        _context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        let mut declaration = declaration(DavResourceState::Collection, &[DavMethod::Options]);
        declaration.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Quota]);
        std::future::ready(Ok(declaration))
    }
}

#[test]
fn provider_rejects_runtime_classes_and_packages_above_the_static_profile() {
    let error = futures::executor::block_on(plan_capabilities_with_provider(
        &Class1DeclaringQuota,
        &DavCapabilityTarget::new(DavPath::new("/").expect("path"), true),
        &DavCapabilityContext::default(),
    ))
    .expect_err("quota exceeds class 1 profile");
    assert_eq!(
        error,
        DavCapabilityEvaluationError::Plan(DavCapabilityPlanError::ExtensionExceedsProfile {
            package: DavExtensionPackage::Quota,
        })
    );
}

struct DeclarationProvider<Profile> {
    declaration: DavCapabilityDeclaration,
    profile: PhantomData<fn() -> Profile>,
}

impl<Profile> DeclarationProvider<Profile> {
    fn new(declaration: DavCapabilityDeclaration) -> Self {
        Self {
            declaration,
            profile: PhantomData,
        }
    }
}

impl<Profile> DavClass1Support for DeclarationProvider<Profile> {}

impl<Profile> DavCapabilityProvider for DeclarationProvider<Profile>
where
    Profile: DavCapabilityProfile<Self>,
{
    type Profile = Profile;

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        _context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        std::future::ready(Ok(self.declaration.clone()))
    }
}

fn profile_error<Profile>(declaration: DavCapabilityDeclaration) -> DavCapabilityEvaluationError
where
    Profile: DavCapabilityProfile<DeclarationProvider<Profile>>,
{
    futures::executor::block_on(plan_capabilities_with_provider(
        &DeclarationProvider::<Profile>::new(declaration),
        &DavCapabilityTarget::new(DavPath::new("/target").expect("path"), false),
        &DavCapabilityContext::default(),
    ))
    .expect_err("declaration must exceed its profile")
}

#[test]
fn provider_rejects_every_runtime_axis_above_its_static_profile() {
    let class1 = declaration(DavResourceState::File, &[DavMethod::Options]);
    assert_eq!(
        profile_error::<DavNonDavProfile>(class1),
        DavCapabilityEvaluationError::Plan(DavCapabilityPlanError::Class1ExceedsProfile)
    );

    let mut class2 = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Lock, DavMethod::Unlock],
    );
    class2.locking = DavLockingCapability::Class2;
    assert_eq!(
        profile_error::<DavClass1Profile>(class2),
        DavCapabilityEvaluationError::Plan(DavCapabilityPlanError::Class2ExceedsProfile)
    );

    let mut class3 = declaration(DavResourceState::File, &[DavMethod::Options]);
    class3.compliance.class3 = true;
    assert_eq!(
        profile_error::<DavClass1Profile>(class3),
        DavCapabilityEvaluationError::Plan(DavCapabilityPlanError::Class3ExceedsProfile)
    );

    let mut partial = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Put]),
    );
    partial.writes.partial_put = DavPartialPutCapability::ContentRangeBytes {
        precondition: DavWritePrecondition::Optional,
    };
    assert_eq!(
        profile_error::<DavNonDavProfile>(partial),
        DavCapabilityEvaluationError::Plan(DavCapabilityPlanError::PartialPutExceedsProfile)
    );

    let mut patch = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Patch]),
    );
    patch.writes.patch = DavPatchCapability::Formats(&PATCH_FORMATS);
    assert_eq!(
        profile_error::<DavNonDavProfile>(patch),
        DavCapabilityEvaluationError::Plan(DavCapabilityPlanError::PatchExceedsProfile)
    );

    let mut private = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Put]),
    );
    private.writes.private_update_range = DavPrivateUpdateRangeCapability::XUpdateRange {
        precondition: DavWritePrecondition::Optional,
    };
    assert_eq!(
        profile_error::<DavNonDavProfile>(private),
        DavCapabilityEvaluationError::Plan(
            DavCapabilityPlanError::PrivateUpdateRangeExceedsProfile
        )
    );
}

struct Class123Provider;

impl DavClass1Support for Class123Provider {}

impl DavClass2Support for Class123Provider {}

impl DavClass3Support for Class123Provider {}

impl DavCapabilityProvider for Class123Provider {
    type Profile = DavClass2And3Profile;

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        _context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        let mut declaration = declaration(
            DavResourceState::File,
            &[DavMethod::Options, DavMethod::Lock, DavMethod::Unlock],
        );
        declaration.locking = DavLockingCapability::Class2;
        declaration.compliance.class3 = true;
        std::future::ready(Ok(declaration))
    }
}

#[test]
fn class_123_profile_requires_both_independent_support_traits() {
    let snapshot = futures::executor::block_on(plan_capabilities_with_provider(
        &Class123Provider,
        &DavCapabilityTarget::new(DavPath::new("/file").expect("path"), false),
        &DavCapabilityContext::default(),
    ))
    .expect("class 1, 2, 3 profile");
    assert_eq!(snapshot.dav_header().expect("DAV header"), "1, 2, 3");
}
