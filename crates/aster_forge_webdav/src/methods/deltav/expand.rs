//! The bounded `DAV:expand-property` report executor and its error responses.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use aster_forge_xml::{XmlError, XmlSafetyError};
use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};

use crate::{
    methods::traversal::DavCancellation,
    ports::backend::{DavBackendError, DavBackendErrorKind},
    wire::multistatus::{
        DavMultiStatusError, DavMultiStatusErrorKind, DavMultiStatusProgress, dav_multistatus_bytes,
    },
    wire::response::DavResponse,
    wire::xml::response::{
        DavMultiStatusItem, DavPropStat, dav_element, dav_error_element, dav_property_name_element,
        dav_text_element,
    },
    wire::xml::{
        DavComposeError, DavPropertyElement, DavRequestedProperty, DavXmlElement, DavXmlError,
        DavXmlNode,
    },
};

use super::{
    DavExpandPropertyRequest, DavExpandPropertySelection, DavReportLimits,
    hrefs::{dav_hrefs, fragment_of, replace_dav_hrefs},
    property_element, response_property, text_response,
};

/// Value returned by an expand-property backend port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavExpandPropertyValue {
    /// The complete property, composed by the server or stored.
    Element(DavPropertyElement),
    /// Property resolved to a list of target hrefs.
    Hrefs(Vec<String>),
}

/// Product port for resolving one property without exposing persistence entities to Forge.
pub trait DavExpandPropertyProvider: Send + Sync {
    /// Resolves one property of one resource; `None` reports the property as absent.
    ///
    /// # Errors
    ///
    /// Returns the product-neutral backend classification on lookup failure.
    fn property<'a>(
        &'a self,
        href: &'a str,
        property: &'a DavRequestedProperty,
    ) -> impl Future<Output = Result<Option<DavExpandPropertyValue>, DavBackendError>> + Send + 'a;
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
    limits.multistatus.validate()?;
    let mut state = DavExpandExecutionState {
        resources: 0,
        properties: 0,
        remaining_bytes: limits.multistatus.maximum_output_bytes,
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
    /// How much more the report can read, starting at the output limit. Each property counts once,
    /// with its name and its value. Nothing is given back for the content of an href, which a
    /// response replaces, or for a resource that turns out to be missing: it was read.
    remaining_bytes: usize,
    active_hrefs: HashSet<String>,
}

impl DavExpandExecutionState {
    fn read(&mut self, bytes: usize) -> Result<(), DavExpandPropertyError> {
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(bytes)
            .ok_or_else(|| response_error(DavMultiStatusErrorKind::OutputLimitExceeded))?;
        Ok(())
    }
}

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
            let mut groups: BTreeMap<u16, Vec<DavPropertyElement>> = BTreeMap::new();
            for selection in selections {
                checkpoint(cancellation)?;
                state.properties = state
                    .properties
                    .checked_add(1)
                    .ok_or(DavExpandPropertyError::PropertyLimitExceeded)?;
                if state.properties > limits.maximum_expanded_properties {
                    return Err(DavExpandPropertyError::PropertyLimitExceeded);
                }
                let value = provider.property(href, &selection.property).await?;
                let (status, property) = match value {
                    None => {
                        let property = dav_property_name_element(&selection.property);
                        state.read(property.content_bytes())?;
                        (StatusCode::NOT_FOUND, property.into())
                    }
                    Some(value) => (
                        StatusCode::OK,
                        expand_selection(
                            provider,
                            value,
                            selection,
                            // At most `maximum_expansion_depth` (checked on entry), so this
                            // never saturates.
                            depth.saturating_add(1),
                            limits,
                            cancellation,
                            state,
                        )
                        .await?,
                    ),
                };
                groups.entry(status.as_u16()).or_default().push(property);
            }
            if groups.is_empty() {
                groups.insert(StatusCode::OK.as_u16(), Vec::new());
            }
            Ok(DavMultiStatusItem::properties(
                href,
                groups
                    .into_iter()
                    .map(|(status, properties)| DavPropStat {
                        status,
                        properties,
                        error: None,
                    })
                    .collect(),
            ))
        }
        .await;
        state.active_hrefs.remove(href);
        result
    })
}

/// Composes one selected property. Nested selections apply to the resources it refers to, at
/// `depth`.
async fn expand_selection<P: DavExpandPropertyProvider, C: DavCancellation>(
    provider: &P,
    value: DavExpandPropertyValue,
    selection: &DavExpandPropertySelection,
    depth: usize,
    limits: DavReportLimits,
    cancellation: &C,
    state: &mut DavExpandExecutionState,
) -> Result<DavPropertyElement, DavExpandPropertyError> {
    let nested = &selection.nested;
    let value = match value {
        DavExpandPropertyValue::Element(value) => response_property(value, &selection.property),
        DavExpandPropertyValue::Hrefs(hrefs) => {
            let mut property = property_element(&selection.property);
            state.read(hrefs.iter().fold(property.content_bytes(), |bytes, href| {
                bytes.saturating_add(href.len())
            }))?;
            let children = if nested.is_empty() {
                hrefs
                    .into_iter()
                    .map(|href| dav_text_element("href", href))
                    .collect()
            } else {
                expand_hrefs(provider, hrefs, nested, depth, limits, cancellation, state).await?
            };
            property.children = children.into_iter().map(DavXmlNode::Element).collect();
            return Ok(property.into());
        }
    };
    state.read(value.content_bytes())?;
    if nested.is_empty() {
        return Ok(value);
    }

    // RFC 3253 §3.8: with nested DAV:property elements, "every DAV:href in the value of the
    // corresponding property is replaced by a DAV:response element". Everything else in the value
    // is kept, and a value without hrefs is not copied.
    let maximum_bytes = limits.multistatus.maximum_output_bytes;
    let value = match value {
        DavPropertyElement::Element(element) => {
            fragment_of(&element, maximum_bytes).map_err(|error| composed_value_error(&error))?
        }
        DavPropertyElement::Fragment(fragment) => fragment,
    };
    let hrefs = dav_hrefs(&value, maximum_bytes).map_err(|error| value_error(&error))?;
    if hrefs.is_empty() {
        return Ok(value.into());
    }
    let (places, hrefs): (Vec<_>, Vec<_>) = hrefs.into_iter().unzip();
    let responses =
        expand_hrefs(provider, hrefs, nested, depth, limits, cancellation, state).await?;
    replace_dav_hrefs(&value, places.into_iter().zip(responses), maximum_bytes)
        .map(Into::into)
        .map_err(|error| composed_value_error(&error))
}

/// Expands each href into the `DAV:response` that replaces it.
async fn expand_hrefs<P: DavExpandPropertyProvider, C: DavCancellation>(
    provider: &P,
    hrefs: Vec<String>,
    selections: &[DavExpandPropertySelection],
    depth: usize,
    limits: DavReportLimits,
    cancellation: &C,
    state: &mut DavExpandExecutionState,
) -> Result<Vec<DavXmlElement>, DavExpandPropertyError> {
    let mut responses = Vec::new();
    for href in hrefs {
        responses.push(
            expand_nested_href(
                provider,
                href,
                selections,
                depth,
                limits,
                cancellation,
                state,
            )
            .await?,
        );
    }
    Ok(responses)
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

/// A property value that cannot be written is a failure of the response that contains it.
/// A value the server composed and could not write: the XML writer's error, or a `WebDAV` rule
/// of the composed model.
fn composed_value_error(error: &DavComposeError) -> DavExpandPropertyError {
    error
        .xml()
        .map_or_else(|| response_error(DavMultiStatusErrorKind::Xml), value_error)
}

fn value_error(error: &XmlError) -> DavExpandPropertyError {
    response_error(match error {
        // Values nested in each other can exceed the limits of a response that has room for each.
        XmlError::Safety(
            XmlSafetyError::OutputTooLarge
            | XmlSafetyError::InputTooLarge
            | XmlSafetyError::TooDeep
            | XmlSafetyError::TooManyNamespaces,
        ) => DavMultiStatusErrorKind::OutputLimitExceeded,
        XmlError::Safety(
            XmlSafetyError::InvalidPolicy
            | XmlSafetyError::ExternalEntity
            | XmlSafetyError::TooManyElements
            | XmlSafetyError::TooManyAttributes
            | XmlSafetyError::TextTooLarge
            | XmlSafetyError::TooManyEvents
            | XmlSafetyError::InvalidEncoding
            | XmlSafetyError::Malformed,
        )
        | XmlError::InvalidXml(_)
        | XmlError::InvalidData(_)
        | XmlError::Io(_) => DavMultiStatusErrorKind::Xml,
    })
}

fn response_error(kind: DavMultiStatusErrorKind) -> DavExpandPropertyError {
    DavMultiStatusError::new(kind, DavMultiStatusProgress::default()).into()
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
        prop.children.extend(
            propstat
                .properties
                .into_iter()
                .map(|property| match property {
                    DavPropertyElement::Element(element) => DavXmlNode::Element(element),
                    DavPropertyElement::Fragment(fragment) => DavXmlNode::Fragment(fragment),
                }),
        );
        element.children.push(DavXmlNode::Element(prop));
        element.children.push(DavXmlNode::Element(dav_text_element(
            "status",
            status_line(propstat.status),
        )));
        // Expand-property builds no propstat with a precondition; the branch keeps this grammar
        // the same as the Multi-Status writer's (RFC 4918 §14.22).
        if let Some(error) = &propstat.error {
            element
                .children
                .push(DavXmlNode::Element(dav_error_element(error)));
        }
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
            return Ok(crate::wire::response::backend_error_response(error));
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
                return Ok(crate::wire::response::backend_error_response(error));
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
