//! Product-neutral `WebDAV` protocol engine contracts for Aster services.
//!
//! This crate owns `WebDAV` paths, request parsing, protocol preconditions, backend ports,
//! response models, and observable operation events. Product repositories own authentication,
//! authorization, workspace scope, persistence, storage policy, quota, and audit semantics.
//!
//! The modules are grouped by role:
//!
//! - [`wire`]: request heads, headers, XML bodies, Multi-Status, and the response model.
//! - [`methods`]: per-method planning and response composition.
//! - [`discovery`]: capability declarations, extension packages, and preferences.
//! - [`ports`]: the backends, credentials, and event sink a product supplies.
//! - [`path`]: the canonical `WebDAV` path, which every group uses.
//! - `transport`: the optional Actix and Axum adapters (features `actix` and `axum`).
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo,
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason
    )
)]

pub mod discovery;
pub mod methods;
pub mod path;
pub mod ports;
#[cfg(any(feature = "actix", feature = "axum"))]
pub mod transport;
pub mod wire;

pub use discovery::capability::{
    DavAccessControlExtension, DavAccessControlSupport, DavActivityExtension, DavActivitySupport,
    DavAddMemberExtension, DavAddMemberSupport, DavAutoVersion, DavBaselineExtension,
    DavBaselineSupport, DavBindingsExtension, DavBindingsSupport, DavCapabilityContext,
    DavCapabilityDeclaration, DavCapabilityEvaluationError, DavCapabilityPlanError,
    DavCapabilityProfile, DavCapabilityProvider, DavCapabilitySnapshot, DavCapabilityTarget,
    DavCheckoutInPlaceExtension, DavCheckoutInPlaceSupport, DavClass1Profile, DavClass1Support,
    DavClass2And3Profile, DavClass2Profile, DavClass2Support, DavClass3Profile, DavClass3Support,
    DavCollectionSyncExtension, DavCollectionSyncSupport, DavCompatibilityCapabilities,
    DavComplianceClasses, DavCurrentPrincipalExtension, DavCurrentPrincipalSupport,
    DavExtendedMkcolExtension, DavExtendedMkcolSupport, DavExtensionMarker, DavLabelExtension,
    DavLabelSupport, DavLockingCapability, DavMergeExtension, DavMergeSupport, DavMethodGateError,
    DavNonDavProfile, DavOrderedCollectionsExtension, DavOrderedCollectionsSupport,
    DavPartialPutCapability, DavPartialPutSupport, DavPatchBodyPolicy, DavPatchCapability,
    DavPatchFormat, DavPatchSupport, DavPreferExtension, DavPreferSupport,
    DavPrivateUpdateRangeCapability, DavPrivateUpdateRangeSupport, DavQuotaExtension,
    DavQuotaSupport, DavRedirectReferencesExtension, DavRedirectReferencesSupport,
    DavResourceState, DavSearchCapabilities, DavSearchExtension, DavSearchGrammar,
    DavSearchSupport, DavUpdateExtension, DavUpdateSupport, DavVersionControlExtension,
    DavVersionControlSupport, DavVersionControlledCollectionExtension,
    DavVersionControlledCollectionSupport, DavVersionHistoryExtension, DavVersionHistorySupport,
    DavVersioningCapabilities, DavVersioningState, DavWithExtension, DavWithPartialPut,
    DavWithPatch, DavWithPrivateUpdateRange, DavWorkingResourceExtension,
    DavWorkingResourceSupport, DavWorkspaceExtension, DavWorkspaceSupport, DavWriteCapabilities,
    DavWritePrecondition, plan_capabilities, plan_capabilities_with_provider,
};
pub use discovery::extension::{
    DavExtensionBodyKind, DavExtensionDescriptor, DavExtensionMethod, DavExtensionPackage,
    DavExtensionSet, DavExtensionSetIter, DavLiveProperty, DavPreferenceSet, DavReportType,
    DavResourceStateSet, extension_body_kind, extension_methods,
};
pub use discovery::preference::{DavPreferencePlan, DavReturnPreference, plan_preferences};
pub use methods::conditional::{
    DavConditionalEvaluationError, DavConditionalOutcome, DavConditionalPlan,
    DavConditionalPlanError, DavConditionalResource, DavRangeEvaluation, plan_conditionals,
    plan_conditionals_with_backends, plan_http_conditionals,
};
pub use methods::deltav::{
    DavExpandPropertyError, DavExpandPropertyProvider, DavExpandPropertyRequest,
    DavExpandPropertySelection, DavExpandPropertyValue, DavReportErrorResponsePolicy,
    DavReportLimits, DavReportPlanError, DavReportRequest, DavVersionControlAction,
    DavVersionControlPlan, DavVersionControlPlanError, DavVersionControlPort,
    DavVersionControlResult, DavVersionProperty, DavVersionPropertyResult, DavVersionReportItem,
    DavVersionTreeRequest, DavVersioningMethodPlan, DavVersioningPrecondition,
    execute_expand_property, execute_version_control, expand_property_error_response,
    plan_report_request, plan_report_request_with_limits, plan_version_control_request,
    plan_versioning_method, report_plan_error_response, version_control_plan_error_response,
    version_control_response, version_tree_response, version_tree_response_with_limits,
    versioning_precondition_response,
};
pub use methods::lock::{
    DavLockPlan, DavLockPlanError, enforce_parent_unlocked, enforce_unlocked,
    lock_acquire_conflict_response, lock_acquire_success_response, lock_discovery_element,
    lock_forbidden_response, lock_limit_response, lock_refresh_success_response,
    lock_xml_error_response, member_locks, plan_lock_request, refresh_lock,
    refresh_token_mismatch_response, unlock, unlock_success_response,
    unlock_token_mismatch_response, write_error_response,
};
pub use methods::mutation::{
    DavMutationCommand, DavMutationComposeError, DavMutationExecutorLimits, DavMutationOperation,
    DavMutationOutcome, DavMutationPort, DavMutationRequest, DavMutationStepError,
    DavMutationStepKind, DavMutationStop, DavMutationTargetRole, DavTreeTransfer,
    DavTreeTransferOutcome, execute_recursive_mutation, mutation_outcome_response,
};
pub use methods::patch::{
    DavPatchPlan, DavPatchPlanError, patch_plan_error_response, plan_patch_request,
};
pub use methods::property::{
    DavCurrentPrincipal, DavLivePropertyError, DavLivePropertyEvaluationError,
    DavLivePropertyMetadata, DavLivePropertyProvider, DavLivePropertyRequirements,
    DavLivePropertyValueSnapshot, DavPropertyMaterializationLimits, DavProppatchAtomicPlan,
    DavQuotaSnapshot, build_live_propfind_item, build_live_propfind_item_with_provider,
    build_proppatch_item, format_creation_date, is_protected_live_property,
    live_property_requirements, plan_atomic_proppatch, property_multistatus_response,
    property_multistatus_response_with_limits, propfind_finite_depth_response,
    propfind_request_label, propfind_xml_error_response, proppatch_xml_error_response,
};
pub use methods::put::{
    DavPartialPutPlan, DavPutPlan, DavPutPlanError, DavPutResourceState, DavPutResponseError,
    DavPutWritePlan, plan_put_request, put_plan_error_response, put_success_response,
};
pub use methods::resource::{
    DavCopyMoveMethod, DavCopyMovePlan, DavMutationFailure, DavMutationPlanError,
    DavMutationResponseError, DavParentCollectionError, collection_created_response,
    delete_success_response, enforce_parent_collection, is_descendant_path,
    mutation_multistatus_response, mutation_multistatus_response_with_limits,
    mutation_plan_error_response, mutation_success_response, plan_copy_move_request,
    replace_relative_prefix, resource_identity_path, same_resource_path,
    validate_collection_create_target, validate_delete_target,
};
pub use methods::traversal::{
    DavCancellation, DavCancellationToken, DavDirectoryPageLimits, DavDirectoryPageState,
    DavDirectoryPageValidationError, DavDirectoryReadError, DavNeverCancelled, DavTraversalBudget,
    DavTraversalError, DavTraversalErrorKind, DavTraversalLimits, DavTraversalProgress,
    DavValidatedDirectoryPage, read_next_directory_page, validate_directory_page,
};
pub use path::{
    DavPath, DavPathError, child_relative_path, decode_relative_path, display_name, encode_href,
    href_for_dav_path, href_for_relative, parent_relative_path,
};
pub use ports::backend::{
    DavBackendError, DavBackendErrorKind, DavContentStream, DavDirectoryEntry,
    DavDirectoryEnumerator, DavDirectoryPage, DavDirectoryPageRequest, DavDownloadOpenError,
    DavFileSystem, DavIfResourceState, DavIfStateResolver, DavLock, DavLockAcquireRequest,
    DavLockAcquireResult, DavLockError, DavLockPreflightError, DavLockRefusal, DavLockRemoval,
    DavLockRenewal, DavLockScope, DavLockSystem, DavMetaData, DavOpenedDownload, DavProp,
    DavRandomWriteHandle, DavRandomWriteSystem, DavRepresentation, DavResourceKind, DavWriteError,
    DavWriteHandle, DavWriteMode, DavWriteOptions, DavWriteSystem, FsError, FsFuture, FsResult,
    LsFuture,
};
pub use ports::credential::{
    DavBlockingLock, DavLockFacts, DavMutationCredentials, DavPrincipal, DavPrincipalId,
    resolve_mutation_credentials,
};
pub use ports::event::{
    DavEvent, DavEventOutcome, DavEventSink, DavObservationError, DavOperation,
    DavOperationObservations, DavProtocolFailureClass, DavStreamOutcome, NoopDavEventSink,
    publish_non_authoritative,
};
pub use wire::headers::{
    DavIfEvaluationError, DavOverwrite, DavProtocolError, DavProtocolErrorKind, DavTreeDepth,
    Depth, Destination, IfHeader, IfResourceGroup, IfStateCondition, IfStateList,
    destination_relative_path, enforce_if_header, enforce_if_header_with_backends,
    parse_copy_depth, parse_delete_depth, parse_if_header, parse_lock_depth, parse_lock_timeout,
    parse_lock_token_header, parse_move_depth, parse_overwrite, parse_propfind_depth,
};
pub use wire::multistatus::{
    DavMultiStatusError, DavMultiStatusErrorKind, DavMultiStatusLimits, DavMultiStatusProgress,
    DavMultiStatusSourceError, DavMultiStatusStream, DavMultiStatusWriter, dav_multistatus_bytes,
    multistatus_stream_response, multistatus_stream_response_with_cancellation,
};
pub use wire::request::{
    DavBodyPolicy, DavMethod, DavMethodSet, DavMethodSetIter, DavRequestHead, DavRequestOrigin,
    DavRequestTarget,
};
pub use wire::response::{
    DavBodyError, DavDownloadBody, DavDownloadMethod, DavDownloadPlan, DavDownloadPlanError,
    DavMultiRangeLimits, DavMultiRangePolicy, DavMultipartDownloadPlan, DavMultipartSegmentPlan,
    DavPlannedDownload, DavRangeLimitBehavior, DavResponse, DavResponseBody,
    backend_error_response, body_error_response, capability_evaluation_error_response,
    conditional_plan_error_response, gate_method, method_not_allowed_response, options_response,
    plan_download_response, plan_download_response_with_multi_range, protocol_error_response,
    range_not_satisfiable_response,
};
pub use wire::xml::response::{
    DavErrorCondition, DavLockXml, DavMultiStatusItem, DavPropStat, dav_element, dav_error_element,
    dav_lock_discovery_element, dav_lock_response_element, dav_property_child_element,
    dav_property_name_element, dav_property_text_element, dav_supported_lock_element,
    dav_text_element,
};
pub use wire::xml::{
    DavLockRequestBody, DavPropertyElement, DavPropertyPatchAction, DavPropertyPatchRequest,
    DavPropfindRequest, DavRequestedProperty, DavXmlElement, DavXmlError, DavXmlFragment,
    DavXmlNode, parse_lock_request, parse_propfind_request, parse_proppatch_request,
};
