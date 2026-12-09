//! Product-neutral RFC 3253 core request planning and response composition.

use aster_forge_xml::XmlSafetyPolicy;
use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderValue, StatusCode};

use crate::wire::xml::parse_report_request;
use crate::{
    discovery::capability::DavCapabilitySnapshot,
    discovery::extension::DavReportType,
    wire::headers::Depth,
    wire::multistatus::DavMultiStatusLimits,
    wire::response::DavResponse,
    wire::xml::response::{DavErrorCondition, dav_error_element},
    wire::xml::{DavPropertyElement, DavRequestedProperty, DavXmlElement, DavXmlError},
};

mod expand;
mod hrefs;
mod version_control;
mod version_tree;

pub use expand::{
    DavExpandPropertyError, DavExpandPropertyProvider, DavExpandPropertyValue,
    execute_expand_property, expand_property_error_response,
};
pub use version_control::{
    DavVersionControlAction, DavVersionControlPlan, DavVersionControlPlanError,
    DavVersionControlPort, DavVersionControlResult, DavVersioningMethodPlan,
    DavVersioningPrecondition, execute_version_control, plan_version_control_request,
    plan_versioning_method, version_control_plan_error_response, version_control_response,
    versioning_precondition_response,
};
pub use version_tree::{
    DavVersionProperty, DavVersionPropertyResult, DavVersionReportItem, version_tree_response,
    version_tree_response_with_limits,
};

const DAV_NAMESPACE: &str = "DAV:";

/// Independent hard limits for REPORT grammar, traversal, and response composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavReportLimits {
    /// Maximum accepted REPORT request body size in bytes.
    pub maximum_input_bytes: usize,
    /// Maximum nesting depth accepted in the request XML.
    pub maximum_xml_depth: usize,
    /// Maximum nested `DAV:property` levels in the request selection AST, counted from one.
    pub maximum_selection_depth: usize,
    /// Maximum `DAV:property` nodes in the request selection AST.
    pub maximum_selection_properties: usize,
    /// Maximum resource expansion hops, counted from zero at the root resource.
    pub maximum_expansion_depth: usize,
    /// Maximum resources visited during expansion, including the root resource.
    pub maximum_expanded_resources: usize,
    /// Maximum backend property lookups performed during expansion.
    pub maximum_expanded_properties: usize,
    /// Multi-Status composition limits applied to the canonical report response.
    pub multistatus: DavMultiStatusLimits,
}

impl DavReportLimits {
    fn is_valid(self) -> bool {
        self.maximum_input_bytes != 0
            && self.maximum_xml_depth != 0
            && self.maximum_selection_depth != 0
            && self.maximum_selection_properties != 0
            && self.maximum_expansion_depth != 0
            && self.maximum_expanded_resources != 0
            && self.maximum_expanded_properties != 0
    }
}

impl Default for DavReportLimits {
    fn default() -> Self {
        let xml = XmlSafetyPolicy::untrusted();
        Self {
            maximum_input_bytes: xml.max_input_bytes,
            maximum_xml_depth: crate::wire::xml::REQUEST_XML_MAX_DEPTH,
            maximum_selection_depth: 16,
            maximum_selection_properties: crate::wire::xml::REQUEST_XML_MAX_ELEMENTS,
            maximum_expansion_depth: 16,
            maximum_expanded_resources: 10_000,
            maximum_expanded_properties: 100_000,
            multistatus: DavMultiStatusLimits::default(),
        }
    }
}

/// One nested RFC 3253 `DAV:property` selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavExpandPropertySelection {
    /// Property selected at this level of the expansion tree.
    pub property: DavRequestedProperty,
    /// Nested selections expanded against each href this property resolves to.
    pub nested: Vec<Self>,
}

/// Parsed `DAV:version-tree` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavVersionTreeRequest {
    /// `None` selects the canonical core default property set.
    pub properties: Option<Vec<DavRequestedProperty>>,
    /// REPORT defaults to Depth 0 when the header is absent.
    pub depth: Depth,
}

/// Parsed `DAV:expand-property` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavExpandPropertyRequest {
    /// Top-level `DAV:property` selections driving the expansion.
    pub properties: Vec<DavExpandPropertySelection>,
    /// REPORT defaults to Depth 0 when the header is absent.
    pub depth: Depth,
}

/// Transport-neutral REPORT request selected through one capability snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavReportRequest {
    /// Parsed `DAV:version-tree` report.
    VersionTree(DavVersionTreeRequest),
    /// Parsed `DAV:expand-property` report.
    ExpandProperty(DavExpandPropertyRequest),
    /// A report owned by another advertised RFC package.
    Other {
        /// Canonical report type carried by the request.
        report: DavReportType,
        /// Request `Depth`, defaulting to zero when the header is absent.
        depth: Depth,
    },
}

impl DavReportRequest {
    /// Returns the canonical REPORT type selected by this request.
    #[must_use]
    pub const fn report_type(&self) -> DavReportType {
        match self {
            Self::VersionTree(_) => DavReportType::VersionTree,
            Self::ExpandProperty(_) => DavReportType::ExpandProperty,
            Self::Other { report, .. } => *report,
        }
    }

    /// Returns the request `Depth`; REPORT defaults to zero when the header is absent.
    #[must_use]
    pub const fn depth(&self) -> Depth {
        match self {
            Self::VersionTree(request) => request.depth,
            Self::ExpandProperty(request) => request.depth,
            Self::Other { depth, .. } => *depth,
        }
    }
}

pub(crate) enum DavParsedReport {
    VersionTree(Option<Vec<DavRequestedProperty>>),
    ExpandProperty(Vec<DavExpandPropertySelection>),
    Other(DavRequestedProperty),
}

/// Failure while parsing and selecting a REPORT through a capability snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavReportPlanError {
    /// Configured limits are zero or otherwise unusable.
    #[error("invalid REPORT limits")]
    InvalidLimits,
    /// Request body failed the bounded XML grammar.
    #[error(transparent)]
    Xml(#[from] DavXmlError),
    /// Report root element is not a known `DAV:` report type. The client's name and namespace
    /// are kept for the response policy but never shown in `Display`.
    #[error("unknown WebDAV REPORT type")]
    UnknownType {
        /// Namespace of the rejected report root.
        namespace: Option<String>,
        /// Local name of the rejected report root.
        name: String,
    },
    /// Report type is known but not advertised by the target snapshot.
    #[error("WebDAV REPORT type is not supported by this resource: {report:?}")]
    NotAvailable {
        /// Report type rejected by the capability snapshot.
        report: DavReportType,
    },
}

/// Product-owned mapping for REPORT selection errors that are not XML syntax failures.
pub trait DavReportErrorResponsePolicy {
    /// Composes the response for a REPORT whose root type is unknown.
    fn unknown_type(&self, namespace: Option<&str>, name: &str) -> DavResponse;
    /// Composes the response for a REPORT type the resource does not advertise.
    fn not_available(&self, report: DavReportType) -> DavResponse;
}

/// Parses a REPORT using the RFC default Depth 0 and default hard limits.
///
/// # Errors
///
/// Returns an error when grammar, limits, or the target capability snapshot reject the report.
pub fn plan_report_request(
    snapshot: &DavCapabilitySnapshot,
    body: &[u8],
) -> Result<DavReportRequest, DavReportPlanError> {
    plan_report_request_with_limits(snapshot, body, None, DavReportLimits::default())
}

/// Parses a REPORT with an explicit parsed Depth and product-configured limits.
///
/// `depth == None` applies the RFC 3253 default of Depth 0. An explicitly supplied Depth is
/// retained even when it is also zero, allowing the product traversal adapter to select the
/// required Multi-Status execution shape.
///
/// # Errors
///
/// Returns an error when grammar, limits, or the target capability snapshot reject the report.
pub fn plan_report_request_with_limits(
    snapshot: &DavCapabilitySnapshot,
    body: &[u8],
    depth: Option<Depth>,
    limits: DavReportLimits,
) -> Result<DavReportRequest, DavReportPlanError> {
    if !limits.is_valid() {
        return Err(DavReportPlanError::InvalidLimits);
    }
    let parsed = parse_report_request(
        body,
        limits.maximum_input_bytes,
        limits.maximum_xml_depth,
        limits.maximum_selection_depth,
        limits.maximum_selection_properties,
    )?;
    let depth = depth.unwrap_or(Depth::Zero);
    let request = match parsed {
        DavParsedReport::VersionTree(properties) => {
            DavReportRequest::VersionTree(DavVersionTreeRequest { properties, depth })
        }
        DavParsedReport::ExpandProperty(properties) => {
            DavReportRequest::ExpandProperty(DavExpandPropertyRequest { properties, depth })
        }
        DavParsedReport::Other(root) => {
            if root.namespace.as_deref() != Some(DAV_NAMESPACE) {
                return Err(DavReportPlanError::UnknownType {
                    namespace: root.namespace,
                    name: root.name,
                });
            }
            let report = report_type(&root.name).ok_or(DavReportPlanError::UnknownType {
                namespace: root.namespace,
                name: root.name,
            })?;
            DavReportRequest::Other { report, depth }
        }
    };
    let report = request.report_type();
    if !snapshot.supports_report(report) {
        return Err(DavReportPlanError::NotAvailable { report });
    }
    Ok(request)
}

/// Builds the protocol response for a REPORT grammar selection failure.
///
/// # Errors
///
/// Returns [`DavXmlError`] when a DAV error body cannot be encoded.
pub fn report_plan_error_response<P: DavReportErrorResponsePolicy>(
    error: &DavReportPlanError,
    policy: &P,
) -> Result<DavResponse, DavXmlError> {
    match error {
        DavReportPlanError::InvalidLimits => {
            Ok(text_response(StatusCode::INTERNAL_SERVER_ERROR, ""))
        }
        DavReportPlanError::Xml(error) => xml_request_error_response(*error),
        DavReportPlanError::UnknownType { namespace, name } => {
            Ok(policy.unknown_type(namespace.as_deref(), name))
        }
        DavReportPlanError::NotAvailable { report } => Ok(policy.not_available(*report)),
    }
}

fn property_element(property: &DavRequestedProperty) -> DavXmlElement {
    let mut element = property.prefix.as_ref().map_or_else(
        || DavXmlElement::new(&property.name),
        |prefix| DavXmlElement::new(&format!("{prefix}:{}", property.name)),
    );
    element.namespace.clone_from(&property.namespace);
    if let Some(namespace) = &property.namespace {
        element.namespaces.insert(
            property.prefix.clone().unwrap_or_default(),
            namespace.clone(),
        );
    }
    element
}

fn relexicalize(mut element: DavXmlElement, property: &DavRequestedProperty) -> DavXmlElement {
    element.name.clone_from(&property.name);
    element.prefix.clone_from(&property.prefix);
    element.namespace.clone_from(&property.namespace);
    if let Some(namespace) = &property.namespace {
        element.namespaces.insert(
            property.prefix.clone().unwrap_or_default(),
            namespace.clone(),
        );
    }
    element
}

/// Gives a composed value the name the request used. A stored one keeps its own.
fn response_property(
    value: DavPropertyElement,
    property: &DavRequestedProperty,
) -> DavPropertyElement {
    match value {
        DavPropertyElement::Element(element) => relexicalize(element, property).into(),
        fragment @ DavPropertyElement::Fragment(_) => fragment,
    }
}

fn text_response(status: StatusCode, body: impl Into<String>) -> DavResponse {
    let mut response = DavResponse::bytes(status, body.into());
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if status.is_client_error() || status.is_server_error() {
        response
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

fn xml_request_error_response(error: DavXmlError) -> Result<DavResponse, DavXmlError> {
    match error {
        DavXmlError::ExternalEntity => xml_response(
            StatusCode::FORBIDDEN,
            &dav_error_element(&DavErrorCondition::NoExternalEntities),
        ),
        DavXmlError::TooLarge => Ok(text_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "WebDAV XML body too large",
        )),
        DavXmlError::TooDeep | DavXmlError::Malformed | DavXmlError::InvalidGrammar => {
            Ok(text_response(StatusCode::BAD_REQUEST, "Invalid XML body"))
        }
    }
}

fn xml_response(status: StatusCode, root: &DavXmlElement) -> Result<DavResponse, DavXmlError> {
    let mut response = DavResponse::bytes(status, root.to_bytes()?);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    if status.is_client_error() || status.is_server_error() {
        response
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    Ok(response)
}

fn report_type(name: &str) -> Option<DavReportType> {
    DavReportType::ALL
        .into_iter()
        .find(|report| report.local_name() == name)
}
