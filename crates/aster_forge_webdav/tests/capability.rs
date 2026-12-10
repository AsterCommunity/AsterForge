//! Contract tests for capability declarations, snapshots, and extension evaluation
//! across protocol plans.

use std::marker::PhantomData;

use aster_forge_webdav::{
    dav_capability_profile,
    discovery::capability::{
        DavAutoVersion, DavCapabilityContext, DavCapabilityDeclaration,
        DavCapabilityEvaluationError, DavCapabilityPlanError, DavCapabilityProfile,
        DavCapabilityProvider, DavCapabilityTarget, DavCheckoutInPlaceSupport, DavClass1Profile,
        DavClass1Support, DavClass2And3Profile, DavClass2Support, DavClass3Profile,
        DavClass3Support, DavCollectionSyncExtension, DavCollectionSyncSupport,
        DavLockingCapability, DavMethodGateError, DavNonDavProfile, DavPartialPutCapability,
        DavPartialPutSupport, DavPatchBodyPolicy, DavPatchCapability, DavPatchFormat,
        DavPatchSupport, DavPreferExtension, DavPreferSupport, DavPrivateUpdateRangeCapability,
        DavPrivateUpdateRangeSupport, DavQuotaExtension, DavQuotaSupport, DavResourceState,
        DavSearchCapabilities, DavSearchExtension, DavSearchGrammar, DavSearchSupport,
        DavVersionControlExtension, DavVersionControlSupport, DavVersionHistorySupport,
        DavVersioningCapabilities, DavVersioningState, DavWithPartialPut, DavWithPatch,
        DavWithPrivateUpdateRange, DavWorkspaceExtension, DavWorkspaceSupport,
        DavWriteCapabilities, DavWritePrecondition, plan_capabilities,
        plan_capabilities_with_provider,
    },
    discovery::extension::{
        DavExtensionPackage, DavExtensionSet, DavLiveProperty, DavPreferenceSet, DavReportType,
        DavResourceStateSet,
    },
    path::DavPath,
    ports::backend::{DavBackendError, DavBackendErrorKind},
    ports::event::DavOperation,
    wire::request::{DavBodyPolicy, DavMethod, DavMethodSet},
    wire::response::{gate_method, method_not_allowed_response, options_response},
};
use http::StatusCode;
use http::header::{ALLOW, CACHE_CONTROL};

static SEARCH_GRAMMARS: [DavSearchGrammar; 2] = [
    DavSearchGrammar::BASICSEARCH,
    DavSearchGrammar::new(
        "https://example.test/query",
        "https://example.test/query/xml",
        "query",
    ),
];
static INVALID_SEARCH_CODED_URL: [DavSearchGrammar; 2] = [
    DavSearchGrammar::BASICSEARCH,
    DavSearchGrammar::new("bad grammar", "DAV:", "bad"),
];
static INVALID_SEARCH_CODED_URL_DELIMITER: [DavSearchGrammar; 2] = [
    DavSearchGrammar::BASICSEARCH,
    DavSearchGrammar::new("urn:valid,urn:other", "DAV:", "bad"),
];
static INVALID_SEARCH_NAMESPACE: [DavSearchGrammar; 2] = [
    DavSearchGrammar::BASICSEARCH,
    DavSearchGrammar::new("urn:valid", "bad namespace", "valid"),
];
static INVALID_SEARCH_LOCAL_NAME: [DavSearchGrammar; 2] = [
    DavSearchGrammar::BASICSEARCH,
    DavSearchGrammar::new("urn:valid", "urn:xml", "has:prefix"),
];
static DUPLICATE_SEARCH_CODED_URL: [DavSearchGrammar; 2] =
    [DavSearchGrammar::BASICSEARCH, DavSearchGrammar::BASICSEARCH];
static DUPLICATE_SEARCH_XML_NAME: [DavSearchGrammar; 2] = [
    DavSearchGrammar::BASICSEARCH,
    DavSearchGrammar::new("urn:other", "DAV:", "basicsearch"),
];

fn declaration(resource: DavResourceState, methods: &[DavMethod]) -> DavCapabilityDeclaration {
    let mut declaration =
        DavCapabilityDeclaration::new(resource, DavMethodSet::from_methods(methods));
    declaration.compliance.class1 = true;
    declaration
}

static PATCH_FORMATS: [DavPatchFormat; 2] = [
    DavPatchFormat {
        media_type: "application/merge-patch+json",
        body_policy: DavPatchBodyPolicy::Bounded { maximum: 4096 },
        precondition: DavWritePrecondition::RequireStrongIfMatch,
    },
    DavPatchFormat {
        media_type: "application/example-patch; version=1",
        body_policy: DavPatchBodyPolicy::Stream,
        precondition: DavWritePrecondition::Optional,
    },
];

#[path = "capability/catalog.rs"]
mod catalog;
#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend serves the protocol suites; these tests name its write port"
)]
mod memory;
#[path = "capability/planning.rs"]
mod planning;
#[path = "capability/profiles.rs"]
mod profiles;
#[path = "capability/snapshot.rs"]
mod snapshot;
#[path = "capability/writes.rs"]
mod writes;
