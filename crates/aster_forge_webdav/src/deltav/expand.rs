//! The bounded `DAV:expand-property` report executor and its error responses.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};

use crate::{
    DavBackendError, DavBackendErrorKind, DavCancellation, DavMultiStatusError,
    DavMultiStatusErrorKind, DavMultiStatusItem, DavPropStat, DavRequestedProperty, DavResponse,
    DavXmlElement, DavXmlError, DavXmlNode, dav_element, dav_multistatus_bytes,
    dav_property_name_element, dav_text_element,
};

use super::{
    DavExpandPropertyRequest, DavExpandPropertySelection, DavReportLimits, property_element,
    relexicalize, text_response,
};

/// Value returned by an expand-property backend port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavExpandPropertyValue {
    /// Property resolved to a complete XML element value.
    Element(DavXmlElement),
    /// Property resolved to a list of target hrefs.
    Hrefs(Vec<String>),
}

/// Product port for resolving one property without exposing persistence entities to Forge.
#[async_trait]
pub trait DavExpandPropertyProvider: Send + Sync {
    /// Resolves one property of one resource; `None` reports the property as absent.
    ///
    /// # Errors
    ///
    /// Returns the product-neutral backend classification on lookup failure.
    async fn property(
        &self,
        href: &str,
        property: &DavRequestedProperty,
    ) -> Result<Option<DavExpandPropertyValue>, DavBackendError>;
}

/// Bounded expand-property execution failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavExpandPropertyError {
    /// Configured limits are zero or otherwise unusable.
    #[error("invalid expand-property limits")]
    InvalidLimits,
    /// Cancellation checkpoint fired before execution completed.
    #[error("expand-property execution was cancelled")]
    Cancelled,
    /// Expansion revisited a resource already on the active path. The `href` is kept for
    /// diagnosis but never shown in `Display`.
    #[error("expand-property cycle detected")]
    Cycle {
        /// URI where the expansion cycle closed.
        href: String,
    },
    /// Nested expansion exceeded the configured depth limit.
    #[error("expand-property depth limit exceeded")]
    DepthLimitExceeded,
    /// Expansion visited more resources than configured.
    #[error("expand-property resource limit exceeded")]
    ResourceLimitExceeded,
    /// Expansion resolved more properties than configured.
    #[error("expand-property property limit exceeded")]
    PropertyLimitExceeded,
    /// Backend lookup failed during expansion.
    #[error(transparent)]
    Backend(#[from] DavBackendError),
    /// Canonical Multi-Status composition exceeded its limits.
    #[error(transparent)]
    MultiStatus(#[from] DavMultiStatusError),
}

/// Executes one bounded `DAV:expand-property` request and composes canonical nested responses.
///
/// Deadline handling is supplied by the same cancellation checkpoint: a transport or product
/// deadline flips its cancellation source, and Forge checks it before every property lookup and
/// nested href traversal.
///
/// # Errors
///
/// Returns a typed limit, cancellation, cycle, backend, or response-composition failure.
pub async fn execute_expand_property<P: DavExpandPropertyProvider, C: DavCancellation>(
    provider: &P,
    root_href: &str,
    request: &DavExpandPropertyRequest,
    limits: DavReportLimits,
    cancellation: &C,
) -> Result<DavResponse, DavExpandPropertyError> {
    if !limits.is_valid() {
        return Err(DavExpandPropertyError::InvalidLimits);
    }
    let mut state = DavExpandExecutionState {
        resources: 0,
        properties: 0,
        active_hrefs: HashSet::new(),
    };
    let item = expand_response_item(
        provider,
        root_href,
        &request.properties,
        0,
        limits,
        cancellation,
        &mut state,
    )
    .await?;
    let mut response = DavResponse::bytes(
        StatusCode::MULTI_STATUS,
        dav_multistatus_bytes([item], limits.multistatus)?,
    );
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    Ok(response)
}

struct DavExpandExecutionState {
    resources: usize,
    properties: usize,
    active_hrefs: HashSet<String>,
}

#[expect(
    clippy::too_many_lines,
    reason = "The nested expand-property executor keeps one bounded traversal transaction and one canonical response grouping boundary."
)]
fn expand_response_item<'a, P: DavExpandPropertyProvider, C: DavCancellation>(
    provider: &'a P,
    href: &'a str,
    selections: &'a [DavExpandPropertySelection],
    depth: usize,
    limits: DavReportLimits,
    cancellation: &'a C,
    state: &'a mut DavExpandExecutionState,
) -> Pin<Box<dyn Future<Output = Result<DavMultiStatusItem, DavExpandPropertyError>> + Send + 'a>> {
    Box::pin(async move {
        checkpoint(cancellation)?;
        if depth > limits.maximum_expansion_depth {
            return Err(DavExpandPropertyError::DepthLimitExceeded);
        }
        state.resources = state
            .resources
            .checked_add(1)
            .ok_or(DavExpandPropertyError::ResourceLimitExceeded)?;
        if state.resources > limits.maximum_expanded_resources {
            return Err(DavExpandPropertyError::ResourceLimitExceeded);
        }
        if !state.active_hrefs.insert(href.to_owned()) {
            return Err(DavExpandPropertyError::Cycle {
                href: href.to_owned(),
            });
        }

        let result = async {
            let mut groups: BTreeMap<u16, Vec<DavXmlElement>> = BTreeMap::new();
            for selection in selections {
                checkpoint(cancellation)?;
                state.properties = state
                    .properties
                    .checked_add(1)
                    .ok_or(DavExpandPropertyError::PropertyLimitExceeded)?;
                if state.properties > limits.maximum_expanded_properties {
                    return Err(DavExpandPropertyError::PropertyLimitExceeded);
                }
                match provider.property(href, &selection.property).await? {
                    None => groups
                        .entry(StatusCode::NOT_FOUND.as_u16())
                        .or_default()
                        .push(dav_property_name_element(&selection.property)),
                    Some(DavExpandPropertyValue::Element(element))
                        if selection.nested.is_empty() =>
                    {
                        groups
                            .entry(StatusCode::OK.as_u16())
                            .or_default()
                            .push(relexicalize(element, &selection.property));
                    }
                    Some(DavExpandPropertyValue::Hrefs(hrefs)) if selection.nested.is_empty() => {
                        let mut property = property_element(&selection.property);
                        property.children.extend(
                            hrefs
                                .into_iter()
                                .map(|href| DavXmlNode::Element(dav_text_element("href", href))),
                        );
                        groups
                            .entry(StatusCode::OK.as_u16())
                            .or_default()
                            .push(property);
                    }
                    Some(DavExpandPropertyValue::Hrefs(hrefs)) => {
                        let mut property = property_element(&selection.property);
                        for nested_href in hrefs {
                            let response = expand_nested_href(
                                provider,
                                nested_href,
                                &selection.nested,
                                depth + 1,
                                limits,
                                cancellation,
                                state,
                            )
                            .await?;
                            property.children.push(DavXmlNode::Element(response));
                        }
                        groups
                            .entry(StatusCode::OK.as_u16())
                            .or_default()
                            .push(property);
                    }
                    // RFC 3253 §3.8: with nested DAV:property elements, "every DAV:href in the
                    // value of the corresponding property is replaced by a DAV:response element".
                    // Everything else in the value is kept; a value without hrefs is unchanged.
                    Some(DavExpandPropertyValue::Element(element)) => {
                        let mut property = relexicalize(element, &selection.property);
                        let mut hrefs = Vec::new();
                        for_each_dav_href(&mut property, |element| hrefs.push(href_text(element)));
                        let mut responses = Vec::with_capacity(hrefs.len());
                        for nested_href in hrefs {
                            responses.push(
                                expand_nested_href(
                                    provider,
                                    nested_href,
                                    &selection.nested,
                                    depth + 1,
                                    limits,
                                    cancellation,
                                    state,
                                )
                                .await?,
                            );
                        }
                        let mut responses = responses.into_iter();
                        for_each_dav_href(&mut property, |element| {
                            if let Some(response) = responses.next() {
                                *element = response;
                            }
                        });
                        groups
                            .entry(StatusCode::OK.as_u16())
                            .or_default()
                            .push(property);
                    }
                }
            }
            if groups.is_empty() {
                groups.insert(StatusCode::OK.as_u16(), Vec::new());
            }
            Ok(DavMultiStatusItem::properties(
                href,
                groups
                    .into_iter()
                    .map(|(status, properties)| DavPropStat { status, properties })
                    .collect(),
            ))
        }
        .await;
        state.active_hrefs.remove(href);
        result
    })
}

/// Expands one href into the DAV:response that replaces it; a missing resource becomes a 404
/// response rather than failing the whole report.
async fn expand_nested_href<P: DavExpandPropertyProvider, C: DavCancellation>(
    provider: &P,
    href: String,
    selections: &[DavExpandPropertySelection],
    depth: usize,
    limits: DavReportLimits,
    cancellation: &C,
    state: &mut DavExpandExecutionState,
) -> Result<DavXmlElement, DavExpandPropertyError> {
    checkpoint(cancellation)?;
    match expand_response_item(
        provider,
        &href,
        selections,
        depth,
        limits,
        cancellation,
        state,
    )
    .await
    {
        Ok(item) => Ok(nested_response_element(item)),
        Err(DavExpandPropertyError::Backend(error))
            if error.kind == DavBackendErrorKind::NotFound =>
        {
            Ok(nested_response_element(DavMultiStatusItem::status(
                href,
                StatusCode::NOT_FOUND.as_u16(),
            )))
        }
        Err(error) => Err(error),
    }
}

/// Calls `visit` on every DAV:href element of `value`, below its root, in one fixed order, without
/// recursion; it does not look inside an href.
fn for_each_dav_href(value: &mut DavXmlElement, mut visit: impl FnMut(&mut DavXmlElement)) {
    let mut pending = vec![value];
    while let Some(element) = pending.pop() {
        for child in &mut element.children {
            if let DavXmlNode::Element(child) = child {
                if child.name == "href" && child.namespace.as_deref() == Some("DAV:") {
                    visit(child);
                } else {
                    pending.push(child);
                }
            }
        }
    }
}

fn href_text(href: &DavXmlElement) -> String {
    let mut text = String::new();
    for child in &href.children {
        if let DavXmlNode::Text(value) | DavXmlNode::CData(value) = child {
            text.push_str(value);
        }
    }
    text.trim().to_owned()
}

fn checkpoint(cancellation: &impl DavCancellation) -> Result<(), DavExpandPropertyError> {
    if cancellation.is_cancelled() {
        Err(DavExpandPropertyError::Cancelled)
    } else {
        Ok(())
    }
}

fn nested_response_element(item: DavMultiStatusItem) -> DavXmlElement {
    let mut response = dav_element("response");
    response
        .children
        .push(DavXmlNode::Element(dav_text_element("href", item.href)));
    if let Some(status) = item.status {
        response.children.push(DavXmlNode::Element(dav_text_element(
            "status",
            status_line(status),
        )));
    }
    for propstat in item.propstats {
        let mut element = dav_element("propstat");
        let mut prop = dav_element("prop");
        prop.children
            .extend(propstat.properties.into_iter().map(DavXmlNode::Element));
        element.children.push(DavXmlNode::Element(prop));
        element.children.push(DavXmlNode::Element(dav_text_element(
            "status",
            status_line(propstat.status),
        )));
        response.children.push(DavXmlNode::Element(element));
    }
    response
}

fn status_line(status: u16) -> String {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    format!(
        "HTTP/1.1 {} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Unknown Status")
    )
}

/// Maps an expand-property execution failure that occurs before a response starts.
///
/// # Errors
///
/// Returns [`DavXmlError`] when a DAV error response cannot be encoded.
pub fn expand_property_error_response(
    error: &DavExpandPropertyError,
) -> Result<DavResponse, DavXmlError> {
    let response = match error {
        DavExpandPropertyError::InvalidLimits => {
            text_response(StatusCode::INTERNAL_SERVER_ERROR, "")
        }
        DavExpandPropertyError::Cancelled => text_response(StatusCode::SERVICE_UNAVAILABLE, ""),
        DavExpandPropertyError::Cycle { .. }
        | DavExpandPropertyError::DepthLimitExceeded
        | DavExpandPropertyError::ResourceLimitExceeded
        | DavExpandPropertyError::PropertyLimitExceeded => {
            text_response(StatusCode::INSUFFICIENT_STORAGE, "")
        }
        DavExpandPropertyError::Backend(error) => {
            return Ok(crate::backend_error_response(error));
        }
        DavExpandPropertyError::MultiStatus(error) => match &error.kind {
            DavMultiStatusErrorKind::ItemLimitExceeded
            | DavMultiStatusErrorKind::PropertyLimitExceeded
            | DavMultiStatusErrorKind::OutputLimitExceeded => {
                text_response(StatusCode::INSUFFICIENT_STORAGE, "")
            }
            DavMultiStatusErrorKind::Cancelled => {
                text_response(StatusCode::SERVICE_UNAVAILABLE, "")
            }
            DavMultiStatusErrorKind::Backend(error) => {
                return Ok(crate::backend_error_response(error));
            }
            DavMultiStatusErrorKind::InvalidLimits
            | DavMultiStatusErrorKind::InvalidItem
            | DavMultiStatusErrorKind::Xml
            | DavMultiStatusErrorKind::Write => {
                text_response(StatusCode::INTERNAL_SERVER_ERROR, "")
            }
        },
    };
    Ok(response)
}
