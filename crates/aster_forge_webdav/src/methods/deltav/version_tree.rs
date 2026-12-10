//! Version resource properties and the `DAV:version-tree` report response.

use std::collections::BTreeMap;

use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};

use crate::{
    ports::backend::DavBackendErrorKind,
    wire::multistatus::{DavMultiStatusError, DavMultiStatusLimits, dav_multistatus_bytes},
    wire::response::DavResponse,
    wire::xml::response::{
        DavMultiStatusItem, DavPropStat, dav_property_name_element, dav_property_text_element,
        dav_text_element,
    },
    wire::xml::{DavPropertyElement, DavRequestedProperty, DavXmlNode},
};

use super::{DAV_NAMESPACE, DavVersionTreeRequest, property_element, response_property};

/// One product-resolved property for an immutable version resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavVersionProperty {
    /// Requested property this outcome belongs to.
    pub property: DavRequestedProperty,
    /// Resolved outcome used to group canonical propstats.
    pub result: DavVersionPropertyResult,
}

impl DavVersionProperty {
    /// Creates a resolved property from an element the server composed or a stored one.
    #[must_use]
    pub fn value(property: DavRequestedProperty, value: impl Into<DavPropertyElement>) -> Self {
        Self {
            property,
            result: DavVersionPropertyResult::Value(value.into()),
        }
    }

    /// Creates a resolved property carrying one text-cdata value.
    #[must_use]
    pub fn text(property: DavRequestedProperty, value: impl Into<String>) -> Self {
        let element = dav_property_text_element(&property, value);
        Self::value(property, element)
    }

    /// Creates a resolved property carrying one or more `DAV:href` children.
    #[must_use]
    pub fn hrefs(property: DavRequestedProperty, hrefs: impl IntoIterator<Item = String>) -> Self {
        let mut element = property_element(&property);
        element.children.extend(
            hrefs
                .into_iter()
                .map(|href| DavXmlNode::Element(dav_text_element("href", href))),
        );
        Self::value(property, element)
    }

    /// Creates a not-found outcome for a property the version does not define.
    #[must_use]
    pub fn missing(property: DavRequestedProperty) -> Self {
        Self {
            property,
            result: DavVersionPropertyResult::Missing,
        }
    }

    /// Creates a backend-failure outcome reported as a per-property status.
    #[must_use]
    pub fn backend_error(property: DavRequestedProperty, kind: DavBackendErrorKind) -> Self {
        Self {
            property,
            result: DavVersionPropertyResult::BackendError(kind),
        }
    }
}

/// Product property outcome grouped into canonical property-level propstats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavVersionPropertyResult {
    /// Property resolved to a value.
    Value(DavPropertyElement),
    /// Version does not define this property.
    Missing,
    /// Backend classification surfaced as the per-property status.
    BackendError(DavBackendErrorKind),
}

/// One version resource supplied by the product history adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavVersionReportItem {
    /// URI of the version resource within the history.
    pub href: String,
    /// Property outcomes resolved by the product history adapter.
    pub properties: Vec<DavVersionProperty>,
}

/// Builds a requested-property-driven bounded version-tree Multi-Status response.
///
/// # Errors
///
/// Returns [`DavMultiStatusError`] when the canonical response exceeds the supplied limits.
pub fn version_tree_response(
    request: &DavVersionTreeRequest,
    versions: Vec<DavVersionReportItem>,
) -> Result<DavResponse, DavMultiStatusError> {
    version_tree_response_with_limits(request, versions, DavMultiStatusLimits::default())
}

/// Builds a requested-property-driven bounded version-tree Multi-Status response.
///
/// # Errors
///
/// Returns [`DavMultiStatusError`] when the canonical response exceeds the supplied limits.
pub fn version_tree_response_with_limits(
    request: &DavVersionTreeRequest,
    versions: Vec<DavVersionReportItem>,
    limits: DavMultiStatusLimits,
) -> Result<DavResponse, DavMultiStatusError> {
    let requested = request
        .properties
        .clone()
        .unwrap_or_else(default_version_tree_properties);
    let items = versions
        .into_iter()
        .map(|version| version_multistatus_item(version, &requested));
    let mut response = DavResponse::bytes(
        StatusCode::MULTI_STATUS,
        dav_multistatus_bytes(items, limits)?,
    );
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    Ok(response)
}

fn version_multistatus_item(
    version: DavVersionReportItem,
    requested: &[DavRequestedProperty],
) -> DavMultiStatusItem {
    let mut groups: BTreeMap<u16, Vec<DavPropertyElement>> = BTreeMap::new();
    for property in requested {
        let resolved = version.properties.iter().find(|candidate| {
            candidate.property.name == property.name
                && candidate.property.namespace == property.namespace
        });
        let (status, element) = match resolved.map(|property| &property.result) {
            Some(DavVersionPropertyResult::Value(value)) => {
                (StatusCode::OK, response_property(value.clone(), property))
            }
            Some(DavVersionPropertyResult::Missing) | None => (
                StatusCode::NOT_FOUND,
                dav_property_name_element(property).into(),
            ),
            Some(DavVersionPropertyResult::BackendError(kind)) => (
                backend_status(*kind),
                dav_property_name_element(property).into(),
            ),
        };
        groups.entry(status.as_u16()).or_default().push(element);
    }
    if groups.is_empty() {
        groups.insert(StatusCode::OK.as_u16(), Vec::new());
    }
    DavMultiStatusItem::properties(
        version.href,
        groups
            .into_iter()
            .map(|(status, properties)| DavPropStat {
                status,
                properties,
                error: None,
            })
            .collect(),
    )
}

fn default_version_tree_properties() -> Vec<DavRequestedProperty> {
    [
        "version-name",
        "creator-displayname",
        "comment",
        "predecessor-set",
        "successor-set",
        "checkout-set",
        "getetag",
        "getcontentlength",
        "getcontenttype",
        "getlastmodified",
    ]
    .into_iter()
    .map(dav_property)
    .collect()
}

fn dav_property(name: &str) -> DavRequestedProperty {
    DavRequestedProperty {
        name: name.to_owned(),
        namespace: Some(DAV_NAMESPACE.to_owned()),
        prefix: Some("D".to_owned()),
    }
}

fn backend_status(kind: DavBackendErrorKind) -> StatusCode {
    match kind {
        DavBackendErrorKind::NotFound => StatusCode::NOT_FOUND,
        DavBackendErrorKind::Forbidden => StatusCode::FORBIDDEN,
        DavBackendErrorKind::Conflict | DavBackendErrorKind::AlreadyExists => StatusCode::CONFLICT,
        DavBackendErrorKind::QuotaExceeded | DavBackendErrorKind::StorageLimit => {
            StatusCode::INSUFFICIENT_STORAGE
        }
        DavBackendErrorKind::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        DavBackendErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
        DavBackendErrorKind::Unsupported => StatusCode::NOT_IMPLEMENTED,
        DavBackendErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
