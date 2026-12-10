//! Write capabilities, PATCH formats and provider failures.

use aster_forge_webdav::{
    ports::backend::{
        DavFileSystem, DavNoRangeWrite, DavResolve, DavResolveError, DavWriteError, DavWriteMode,
        DavWriteOptions, DavWriteSystem,
    },
    ports::credential::DavMutationCredentials,
};

use super::memory::{Memory, MemoryWrite, Meta, PathTarget};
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
        patch: DavPatchCapability::Disabled,
        private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
            precondition: DavWritePrecondition::Optional,
        },
    };
    let snapshot = plan_capabilities(write_declaration).expect("write capabilities");
    // sabre/dav (https://sabre.io/dav/http-patch/) asks for its token next to the classes.
    assert_eq!(
        snapshot.dav_header().expect("class 1"),
        "1, sabredav-partialupdate"
    );
    // RFC 5789 §3.1: the one patch format Forge runs.
    assert_eq!(
        snapshot.accept_patch_header().expect("Accept-Patch"),
        "application/x-sabredav-partialupdate"
    );

    let mut partial_without_put = declaration(DavResourceState::File, &[DavMethod::Options]);
    partial_without_put.writes.partial_put = DavPartialPutCapability::ContentRangeBytes {
        precondition: DavWritePrecondition::Optional,
    };
    assert_eq!(
        plan_capabilities(partial_without_put),
        Err(DavCapabilityPlanError::PartialPutWithoutPut)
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
}

/// Product-declared RFC 5789 formats have no port yet (`AsterForge#631`): a declaration naming any
/// is refused, with or without PATCH, so no PATCH is left for a product to run itself.
#[test]
fn product_patch_formats_are_refused_until_their_port_exists() {
    for methods in [
        &[DavMethod::Options, DavMethod::Patch][..],
        &[DavMethod::Options][..],
    ] {
        for formats in [&PATCH_FORMATS[..], &[]] {
            let mut declaration = declaration(DavResourceState::File, methods);
            declaration.writes.patch = DavPatchCapability::Formats(formats);
            assert_eq!(
                plan_capabilities(declaration),
                Err(DavCapabilityPlanError::PatchFormatsWithoutPort),
                "{methods:?}"
            );
        }
    }
}

/// The write port of [`CompleteWriteProvider`]'s partial updates: the memory backend, whose range
/// write is real.
struct CompleteWriteProvider;

impl DavPartialPutSupport for CompleteWriteProvider {
    type Writes = Memory;
}

impl DavPatchSupport for CompleteWriteProvider {}

impl DavPrivateUpdateRangeSupport for CompleteWriteProvider {
    type Writes = Memory;
}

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
            patch: DavPatchCapability::Disabled,
            private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
                precondition: DavWritePrecondition::RequireStrongIfMatch,
            },
        };
        std::future::ready(Ok(declaration))
    }
}

/// A write port without range writes: `RangeHandle = DavNoRangeWrite`. Planning only names its
/// type, so its methods are never called.
struct NoRanges;

impl DavResolve for NoRanges {
    type Target = PathTarget;

    fn resolve(
        &self,
        _path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Err(DavResolveError::Internal))
    }
}

impl DavFileSystem for NoRanges {
    type Metadata = Meta;

    fn metadata(
        &self,
        _target: &PathTarget,
    ) -> impl Future<Output = Result<Meta, DavBackendError>> + Send {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Internal)))
    }

    fn create_dir(
        &self,
        _target: &PathTarget,
        _credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(Err(
            DavBackendError::new(DavBackendErrorKind::Internal).into()
        ))
    }
}

impl DavWriteSystem for NoRanges {
    type Handle = MemoryWrite;
    type RangeHandle = DavNoRangeWrite;

    fn open_write<'a>(
        &'a self,
        _target: &'a PathTarget,
        _mode: DavWriteMode<'a, Meta>,
        _options: DavWriteOptions,
    ) -> impl Future<Output = Result<MemoryWrite, DavWriteError>> + Send + 'a {
        std::future::ready(Err(
            DavBackendError::new(DavBackendErrorKind::Internal).into()
        ))
    }
}

/// Declares one partial update, through the one profile wrapper `P`, with a write port that has
/// no range write.
struct NoRangeProvider<P>(DavWriteCapabilities, PhantomData<fn() -> P>);

impl<P> DavPartialPutSupport for NoRangeProvider<P> {
    type Writes = NoRanges;
}

impl<P> DavPrivateUpdateRangeSupport for NoRangeProvider<P> {
    type Writes = NoRanges;
}

impl<P: DavCapabilityProfile<Self>> DavCapabilityProvider for NoRangeProvider<P> {
    type Profile = P;

    fn capabilities(
        &self,
        _target: &DavCapabilityTarget,
        _context: &DavCapabilityContext,
    ) -> impl Future<Output = Result<DavCapabilityDeclaration, DavBackendError>> {
        // PATCH only with the sabre/dav partial update, so the declaration is otherwise valid.
        let methods = if self.0.private_update_range == DavPrivateUpdateRangeCapability::Disabled {
            DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Put])
        } else {
            DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Put, DavMethod::Patch])
        };
        let mut declaration = DavCapabilityDeclaration::new(DavResourceState::File, methods);
        declaration.writes = self.0;
        std::future::ready(Ok(declaration))
    }
}

fn plan_without_range_write<P: DavCapabilityProfile<NoRangeProvider<P>>>(
    writes: DavWriteCapabilities,
) -> Result<
    aster_forge_webdav::discovery::capability::DavCapabilitySnapshot,
    DavCapabilityEvaluationError,
> {
    futures::executor::block_on(plan_capabilities_with_provider(
        &NoRangeProvider::<P>(writes, PhantomData),
        &DavCapabilityTarget::new(DavPath::new("/file").expect("path"), false),
        &DavCapabilityContext::default(),
    ))
}

/// Fail fast: a partial update whose write port has no range write (`RangeHandle =
/// DavNoRangeWrite`) is refused when it is declared, with an error that says what to implement,
/// never answered 405 or 500 by every request that uses it. Each mechanism is checked through its
/// own profile wrapper.
#[test]
fn a_partial_update_without_a_range_write_is_refused_when_declared() {
    let partial_put = DavWriteCapabilities {
        partial_put: DavPartialPutCapability::ContentRangeBytes {
            precondition: DavWritePrecondition::Optional,
        },
        ..DavWriteCapabilities::default()
    };
    let update_range = DavWriteCapabilities {
        private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
            precondition: DavWritePrecondition::Optional,
        },
        ..DavWriteCapabilities::default()
    };
    for error in [
        plan_without_range_write::<DavWithPartialPut<DavNonDavProfile>>(partial_put),
        plan_without_range_write::<DavWithPrivateUpdateRange<DavNonDavProfile>>(update_range),
    ] {
        let error = error.expect_err("no range write");
        assert_eq!(
            error,
            DavCapabilityEvaluationError::Plan(
                DavCapabilityPlanError::PartialUpdateWithoutRangeWrite
            )
        );
        assert!(error.to_string().contains("open_range_write"), "{error}");
    }
    // The same declarations plan with a write port whose range write is real.
    assert!(
        futures::executor::block_on(plan_capabilities_with_provider(
            &CompleteWriteProvider,
            &DavCapabilityTarget::new(DavPath::new("/file").expect("path"), false),
            &DavCapabilityContext::default(),
        ))
        .is_ok()
    );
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
