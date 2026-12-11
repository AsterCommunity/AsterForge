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
}

/// Which declaration [`CompleteProvider`] makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Complete,
    Minimal,
}

impl CompleteProvider {
    /// The full declaration, or with `Profile::Minimal` a runtime subset of it.
    fn declaration(profile: Profile) -> DavCapabilityDeclaration {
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
        if profile == Profile::Minimal {
            declaration.extensions = DavExtensionSet::from_packages(&[
                DavExtensionPackage::Quota,
                DavExtensionPackage::Prefer,
            ]);
            declaration.methods =
                DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Propfind]);
            declaration.search = DavSearchCapabilities::default();
            declaration.versioning = DavVersioningCapabilities::default();
        }
        declaration
    }
}

#[test]
fn aggregate_profile_compiles_from_marker_traits_and_runtime_can_select_a_subset() {
    let complete =
        plan_capabilities::<CompleteProvider>(CompleteProvider::declaration(Profile::Complete))
            .expect("complete profile");
    assert_eq!(
        complete.dav_header().expect("DAV header"),
        "1, 3, version-control"
    );
    assert_eq!(complete.preferences(), DavPreferenceSet::all());

    let subset =
        plan_capabilities::<CompleteProvider>(CompleteProvider::declaration(Profile::Minimal))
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
}

impl WorkspaceProvider {
    fn declaration() -> DavCapabilityDeclaration {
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
        declaration
    }
}

#[test]
fn workspace_marker_includes_all_rfc_prerequisite_packages_in_the_static_profile() {
    let snapshot = plan_capabilities::<WorkspaceProvider>(WorkspaceProvider::declaration())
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
}

impl Class1DeclaringQuota {
    fn declaration() -> DavCapabilityDeclaration {
        let mut declaration = declaration(DavResourceState::Collection, &[DavMethod::Options]);
        declaration.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Quota]);
        declaration
    }
}

#[test]
fn provider_rejects_runtime_classes_and_packages_above_the_static_profile() {
    let error = plan_capabilities::<Class1DeclaringQuota>(Class1DeclaringQuota::declaration())
        .expect_err("quota exceeds class 1 profile");
    assert_eq!(
        error,
        DavCapabilityPlanError::ExtensionExceedsProfile {
            package: DavExtensionPackage::Quota,
        }
    );
}

/// A provider whose profile is `Profile`: the declarations each test plans are its own.
struct ProfileProvider<Profile>(PhantomData<fn() -> Profile>);

impl<Profile> DavClass1Support for ProfileProvider<Profile> {}

impl<Profile> DavCapabilityProvider for ProfileProvider<Profile>
where
    Profile: DavCapabilityProfile<Self>,
{
    type Profile = Profile;
}

fn profile_error<Profile>(declaration: DavCapabilityDeclaration) -> DavCapabilityPlanError
where
    Profile: DavCapabilityProfile<ProfileProvider<Profile>>,
{
    plan_capabilities::<ProfileProvider<Profile>>(declaration)
        .expect_err("declaration must exceed its profile")
}

#[test]
fn provider_rejects_every_runtime_axis_above_its_static_profile() {
    let class1 = declaration(DavResourceState::File, &[DavMethod::Options]);
    assert_eq!(
        profile_error::<DavNonDavProfile>(class1),
        DavCapabilityPlanError::Class1ExceedsProfile
    );

    let mut class2 = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Lock, DavMethod::Unlock],
    );
    class2.locking = DavLockingCapability::Class2;
    assert_eq!(
        profile_error::<DavClass1Profile>(class2),
        DavCapabilityPlanError::Class2ExceedsProfile
    );

    let mut class3 = declaration(DavResourceState::File, &[DavMethod::Options]);
    class3.compliance.class3 = true;
    assert_eq!(
        profile_error::<DavClass1Profile>(class3),
        DavCapabilityPlanError::Class3ExceedsProfile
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
        DavCapabilityPlanError::PartialPutExceedsProfile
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
        DavCapabilityPlanError::PrivateUpdateRangeExceedsProfile
    );
}

struct Class123Provider;

impl DavClass1Support for Class123Provider {}

impl DavClass2Support for Class123Provider {}

impl DavClass3Support for Class123Provider {}

impl DavCapabilityProvider for Class123Provider {
    type Profile = DavClass2And3Profile;
}

impl Class123Provider {
    fn declaration() -> DavCapabilityDeclaration {
        let mut declaration = declaration(
            DavResourceState::File,
            &[DavMethod::Options, DavMethod::Lock, DavMethod::Unlock],
        );
        declaration.locking = DavLockingCapability::Class2;
        declaration.compliance.class3 = true;
        declaration
    }
}

#[test]
fn class_123_profile_requires_both_independent_support_traits() {
    let snapshot = plan_capabilities::<Class123Provider>(Class123Provider::declaration())
        .expect("class 1, 2, 3 profile");
    assert_eq!(snapshot.dav_header().expect("DAV header"), "1, 2, 3");
}

/// Fail fast: a product validates every declaration it can produce at startup and on reload, so a
/// declaration past its profile stops the process instead of answering 500 to the requests that
/// meet it.
#[test]
fn validate_capabilities_refuses_the_first_declaration_past_the_profile() {
    let class1 = declaration(DavResourceState::File, &[DavMethod::Options]);
    let mut quota = declaration(DavResourceState::Collection, &[DavMethod::Options]);
    quota.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Quota]);
    assert_eq!(
        validate_capabilities::<Class1DeclaringQuota>([class1.clone()]),
        Ok(())
    );
    assert_eq!(
        validate_capabilities::<Class1DeclaringQuota>([class1, quota]),
        Err(DavCapabilityPlanError::ExtensionExceedsProfile {
            package: DavExtensionPackage::Quota,
        })
    );
}

/// A refused declaration a request meets anyway answers 500, and the first refusal of a run is
/// logged at ERROR with the rule it broke; the rest of the run stays at DEBUG.
#[test]
fn a_refused_declaration_answers_500_and_logs_one_error() {
    let refusal = DavCapabilityPlanError::ExtensionExceedsProfile {
        package: DavExtensionPackage::Quota,
    };
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    for _ in 0..3 {
        let response = logs.capture(|| capability_plan_error_response(&refusal));
        assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.headers.get(CACHE_CONTROL).unwrap(), "no-store");
    }
    let text = logs.text();
    let errors = text
        .lines()
        .filter(|line| line.starts_with("ERROR "))
        .count();
    assert_eq!(errors, 1, "{text}");
    assert!(text.contains(&refusal.to_string()), "{text}");
}
