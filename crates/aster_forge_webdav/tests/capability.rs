//! Contract tests for capability declarations, snapshots, and extension evaluation
//! across protocol plans.

use std::marker::PhantomData;

use aster_forge_webdav::{
    DavAutoVersion, DavBackendError, DavBackendErrorKind, DavBodyPolicy, DavCapabilityContext,
    DavCapabilityDeclaration, DavCapabilityEvaluationError, DavCapabilityPlanError,
    DavCapabilityProfile, DavCapabilityProvider, DavCapabilityTarget, DavCheckoutInPlaceSupport,
    DavClass1Profile, DavClass1Support, DavClass2And3Profile, DavClass2Support, DavClass3Profile,
    DavClass3Support, DavCollectionSyncExtension, DavCollectionSyncSupport, DavExtensionPackage,
    DavExtensionSet, DavLiveProperty, DavLockingCapability, DavMethod, DavMethodGateError,
    DavMethodSet, DavNonDavProfile, DavOperation, DavPartialPutCapability, DavPartialPutSupport,
    DavPatchBodyPolicy, DavPatchCapability, DavPatchFormat, DavPatchSupport, DavPath,
    DavPreferExtension, DavPreferSupport, DavPreferenceSet, DavPrivateUpdateRangeCapability,
    DavPrivateUpdateRangeSupport, DavQuotaExtension, DavQuotaSupport, DavReportType,
    DavResourceState, DavResourceStateSet, DavSearchCapabilities, DavSearchExtension,
    DavSearchGrammar, DavSearchSupport, DavVersionControlExtension, DavVersionControlSupport,
    DavVersionHistorySupport, DavVersioningCapabilities, DavVersioningState, DavWithPartialPut,
    DavWithPatch, DavWithPrivateUpdateRange, DavWorkspaceExtension, DavWorkspaceSupport,
    DavWriteCapabilities, DavWritePrecondition, dav_capability_profile, gate_method,
    method_not_allowed_response, options_response, plan_capabilities,
    plan_capabilities_with_provider,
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
#[path = "capability/planning.rs"]
mod planning;
#[path = "capability/profiles.rs"]
mod profiles;
#[path = "capability/snapshot.rs"]
mod snapshot;
#[path = "capability/writes.rs"]
mod writes;
