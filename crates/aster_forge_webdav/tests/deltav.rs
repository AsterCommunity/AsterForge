//! Contract tests for the `DeltaV` extension:
//! version-control reports, baselines, and version-tree behavior.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_webdav::{
    discovery::capability::{
        DavAutoVersion, DavCapabilityDeclaration, DavCapabilitySnapshot, DavResourceState,
        DavVersioningCapabilities, DavVersioningState, plan_capabilities,
    },
    discovery::extension::{DavExtensionPackage, DavExtensionSet, DavReportType},
    methods::deltav::{
        DavExpandPropertyError, DavExpandPropertyProvider, DavExpandPropertyValue,
        DavReportErrorResponsePolicy, DavReportLimits, DavReportPlanError, DavReportRequest,
        DavVersionControlAction, DavVersionControlPlan, DavVersionControlPlanError,
        DavVersionControlPort, DavVersionControlResult, DavVersionProperty, DavVersionReportItem,
        DavVersionTreeRequest, DavVersioningMethodPlan, DavVersioningPrecondition,
        execute_expand_property, execute_version_control, expand_property_error_response,
        plan_report_request, plan_report_request_with_limits, plan_version_control_request,
        plan_versioning_method, report_plan_error_response, version_control_plan_error_response,
        version_control_response, version_tree_response, version_tree_response_with_limits,
        versioning_precondition_response,
    },
    methods::traversal::DavCancellationToken,
    path::DavPath,
    ports::backend::{DavBackendError, DavBackendErrorKind, DavLockRefusal, DavWriteError},
    wire::headers::Depth,
    wire::multistatus::{
        DavMultiStatusError, DavMultiStatusErrorKind, DavMultiStatusLimits, DavMultiStatusProgress,
    },
    wire::request::{DavMethod, DavMethodSet},
    wire::response::{DavResponse, DavResponseBody},
    wire::xml::response::dav_property_text_element,
    wire::xml::{DavRequestedProperty, DavXmlElement, DavXmlError, DavXmlFragment, DavXmlNode},
};
use aster_forge_xml::BorrowedDocument;
use futures::executor::block_on;
use http::StatusCode;

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend serves the protocol suites; this one names its write port"
)]
mod memory;
#[path = "support/profile.rs"]
mod profile;
use profile::Unlimited;

fn body_text(response: &DavResponse) -> String {
    let DavResponseBody::Bytes(body) = &response.body else {
        panic!("response should contain bytes");
    };
    String::from_utf8(body.to_vec()).expect("UTF-8 response")
}

fn dav_property(name: &str) -> DavRequestedProperty {
    DavRequestedProperty {
        name: name.to_owned(),
        namespace: Some("DAV:".to_owned()),
        prefix: Some("D".to_owned()),
    }
}

fn versioning_snapshot(
    resource: DavResourceState,
    state: DavVersioningState,
    methods: &[DavMethod],
) -> DavCapabilitySnapshot {
    let mut declaration =
        DavCapabilityDeclaration::new(resource, DavMethodSet::from_methods(methods));
    declaration.compliance.class1 = true;
    declaration.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    if methods.contains(&DavMethod::Lock) && methods.contains(&DavMethod::Unlock) {
        declaration.locking =
            aster_forge_webdav::discovery::capability::DavLockingCapability::Class2;
    }
    declaration.versioning = DavVersioningCapabilities {
        state,
        ..DavVersioningCapabilities::default()
    };
    plan_capabilities::<Unlimited>(declaration).expect("versioning snapshot")
}

fn report_snapshot(state: DavVersioningState) -> DavCapabilitySnapshot {
    versioning_snapshot(
        DavResourceState::File,
        state,
        &[DavMethod::Options, DavMethod::Report],
    )
}

fn bounded_report_limits() -> DavReportLimits {
    DavReportLimits {
        maximum_input_bytes: 4096,
        maximum_xml_depth: 8,
        maximum_selection_depth: 4,
        maximum_selection_properties: 8,
        maximum_expansion_depth: 4,
        maximum_expanded_resources: 8,
        maximum_expanded_properties: 8,
        multistatus: DavMultiStatusLimits::default(),
    }
}

struct ReportResponsePolicy;

impl DavReportErrorResponsePolicy for ReportResponsePolicy {
    fn unknown_type(&self, namespace: Option<&str>, name: &str) -> DavResponse {
        DavResponse::bytes(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("unknown {namespace:?} {name}"),
        )
    }

    fn not_available(&self, report: DavReportType) -> DavResponse {
        DavResponse::bytes(
            StatusCode::CONFLICT,
            format!("unavailable {}", report.local_name()),
        )
    }
}

#[derive(Default)]
struct ExpandProvider {
    values: HashMap<(String, String), Result<Option<DavExpandPropertyValue>, DavBackendError>>,
}

struct CancellingExpandProvider {
    cancellation: DavCancellationToken,
    calls: AtomicUsize,
}

impl DavExpandPropertyProvider for CancellingExpandProvider {
    fn property(
        &self,
        _href: &str,
        _property: &DavRequestedProperty,
    ) -> impl Future<Output = Result<Option<DavExpandPropertyValue>, DavBackendError>> + Send {
        std::future::ready({
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.cancellation.cancel();
            Ok(None)
        })
    }
}

impl ExpandProvider {
    fn set(
        &mut self,
        href: &str,
        property: &str,
        value: Result<Option<DavExpandPropertyValue>, DavBackendError>,
    ) {
        self.values
            .insert((href.to_owned(), property.to_owned()), value);
    }
}

impl DavExpandPropertyProvider for ExpandProvider {
    fn property(
        &self,
        href: &str,
        property: &DavRequestedProperty,
    ) -> impl Future<Output = Result<Option<DavExpandPropertyValue>, DavBackendError>> + Send {
        std::future::ready({
            self.values
                .get(&(href.to_owned(), property.name.clone()))
                .cloned()
                .unwrap_or(Ok(None))
        })
    }
}

fn expand_request(body: &[u8]) -> aster_forge_webdav::methods::deltav::DavExpandPropertyRequest {
    let snapshot = report_snapshot(DavVersioningState::CheckedIn);
    let DavReportRequest::ExpandProperty(request) =
        plan_report_request(&snapshot, body).expect("expand request")
    else {
        panic!("expected expand request");
    };
    request
}

#[path = "deltav/expand_property.rs"]
mod expand_property;
#[path = "deltav/reports.rs"]
mod reports;
#[path = "deltav/version_control.rs"]
mod version_control;
#[path = "deltav/version_tree.rs"]
mod version_tree;
