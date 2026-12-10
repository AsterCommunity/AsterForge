//! Write capabilities, PATCH formats and provider failures.

use super::*;

#[test]
fn write_capabilities_remain_independent_from_rfc_package_tokens() {
    let mut write_declaration = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Put, DavMethod::Patch],
    );
    write_declaration.writes = DavWriteCapabilities {
        partial_put: DavPartialPutCapability::ContentRangeBytes {
            precondition: DavWritePrecondition::RequireStrongIfMatch,
        },
        patch: DavPatchCapability::Formats(&PATCH_FORMATS),
        private_update_range: DavPrivateUpdateRangeCapability::Disabled,
    };
    let snapshot = plan_capabilities(write_declaration).expect("write capabilities");
    assert_eq!(snapshot.dav_header().expect("class 1"), "1");
    assert_eq!(
        snapshot.accept_patch_header().expect("Accept-Patch"),
        "application/merge-patch+json, application/example-patch; version=1"
    );

    let mut partial_without_put = declaration(DavResourceState::File, &[DavMethod::Options]);
    partial_without_put.writes.partial_put = DavPartialPutCapability::ContentRangeBytes {
        precondition: DavWritePrecondition::Optional,
    };
    assert_eq!(
        plan_capabilities(partial_without_put),
        Err(DavCapabilityPlanError::PartialPutWithoutPut)
    );
}

#[test]
fn planner_rejects_incomplete_runtime_extension_and_write_declarations() {
    let mut extension_without_class1 = DavCapabilityDeclaration::new(
        DavResourceState::Collection,
        DavMethodSet::from_methods(&[DavMethod::Options]),
    );
    extension_without_class1.extensions =
        DavExtensionSet::from_packages(&[DavExtensionPackage::Quota]);
    assert_eq!(
        plan_capabilities(extension_without_class1),
        Err(DavCapabilityPlanError::ExtensionWithoutClass1 {
            package: DavExtensionPackage::Quota,
        })
    );

    let mut grammars_without_search =
        declaration(DavResourceState::Collection, &[DavMethod::Options]);
    grammars_without_search.search = DavSearchCapabilities {
        grammars: &[DavSearchGrammar::BASICSEARCH],
    };
    assert_eq!(
        plan_capabilities(grammars_without_search),
        Err(DavCapabilityPlanError::SearchGrammarsWithoutPackage)
    );

    // sabre/dav's X-Update-Range runs on PATCH (https://sabre.io/dav/http-patch/).
    let mut private_without_patch = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Put],
    );
    private_without_patch.writes.private_update_range =
        DavPrivateUpdateRangeCapability::XUpdateRange {
            precondition: DavWritePrecondition::Optional,
        };
    assert_eq!(
        plan_capabilities(private_without_patch),
        Err(DavCapabilityPlanError::PrivateUpdateRangeWithoutPatch)
    );

    let patch_without_formats = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Patch],
    );
    assert_eq!(
        plan_capabilities(patch_without_formats),
        Err(DavCapabilityPlanError::PatchWithoutFormats)
    );

    let mut empty_formats = declaration(
        DavResourceState::File,
        &[DavMethod::Options, DavMethod::Patch],
    );
    empty_formats.writes.patch = DavPatchCapability::Formats(&[]);
    assert_eq!(
        plan_capabilities(empty_formats),
        Err(DavCapabilityPlanError::PatchWithoutFormats)
    );

    let mut formats_without_patch = declaration(DavResourceState::File, &[DavMethod::Options]);
    formats_without_patch.writes.patch = DavPatchCapability::Formats(&PATCH_FORMATS);
    assert_eq!(
        plan_capabilities(formats_without_patch),
        Err(DavCapabilityPlanError::PatchFormatsWithoutMethod)
    );
}

#[test]
fn patch_formats_use_complete_mime_equality_for_validation() {
    static INVALID: [DavPatchFormat; 1] = [DavPatchFormat {
        media_type: "not a media type",
        body_policy: DavPatchBodyPolicy::Stream,
        precondition: DavWritePrecondition::Optional,
    }];
    static DUPLICATE: [DavPatchFormat; 2] = [
        DavPatchFormat {
            media_type: "application/merge-patch+json",
            body_policy: DavPatchBodyPolicy::Stream,
            precondition: DavWritePrecondition::Optional,
        },
        DavPatchFormat {
            media_type: "APPLICATION/MERGE-PATCH+JSON",
            body_policy: DavPatchBodyPolicy::Bounded { maximum: 0 },
            precondition: DavWritePrecondition::RequireStrongIfMatch,
        },
    ];
    for (formats, expected) in [
        (&INVALID[..], DavCapabilityPlanError::InvalidPatchMediaType),
        (
            &DUPLICATE[..],
            DavCapabilityPlanError::DuplicatePatchMediaType,
        ),
    ] {
        let mut declaration = declaration(
            DavResourceState::File,
            &[DavMethod::Options, DavMethod::Patch],
        );
        declaration.writes.patch = DavPatchCapability::Formats(formats);
        assert_eq!(plan_capabilities(declaration), Err(expected));
    }
}

struct CompleteWriteProvider;

impl DavPartialPutSupport for CompleteWriteProvider {}

impl DavPatchSupport for CompleteWriteProvider {}

impl DavPrivateUpdateRangeSupport for CompleteWriteProvider {}

impl DavCapabilityProvider for CompleteWriteProvider {
    type Profile = DavWithPrivateUpdateRange<DavWithPatch<DavWithPartialPut<DavNonDavProfile>>>;

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        _context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        let mut declaration = DavCapabilityDeclaration::new(
            DavResourceState::File,
            DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Put, DavMethod::Patch]),
        );
        declaration.writes = DavWriteCapabilities {
            partial_put: DavPartialPutCapability::ContentRangeBytes {
                precondition: DavWritePrecondition::RequireStrongIfMatch,
            },
            patch: DavPatchCapability::Formats(&PATCH_FORMATS),
            private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
                precondition: DavWritePrecondition::RequireStrongIfMatch,
            },
        };
        std::future::ready(Ok(declaration))
    }
}

#[test]
fn composable_write_profiles_still_compile_without_extension_packages() {
    let snapshot = futures::executor::block_on(plan_capabilities_with_provider(
        &CompleteWriteProvider,
        &DavCapabilityTarget::new(DavPath::new("/file").expect("path"), false),
        &DavCapabilityContext::default(),
    ))
    .expect("write profile");
    assert!(snapshot.allows(DavMethod::Put));
    assert!(snapshot.allows(DavMethod::Patch));
}

struct FailingProvider;

impl DavCapabilityProvider for FailingProvider {
    type Profile = DavNonDavProfile;

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        _context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Internal)))
    }
}

#[test]
fn provider_backend_failures_remain_distinct_from_plan_failures() {
    let error = futures::executor::block_on(plan_capabilities_with_provider(
        &FailingProvider,
        &DavCapabilityTarget::new(DavPath::new("/file").expect("path"), false),
        &DavCapabilityContext::default(),
    ))
    .expect_err("backend error");
    assert_eq!(
        error,
        DavCapabilityEvaluationError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
    );
}
