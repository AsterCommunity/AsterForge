//! `WebDAV` property selection and propstat composition.

use std::collections::BTreeMap;
use std::time::SystemTime;

use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};

use crate::wire::response::{xml_document_response, xml_request_error_response};
use crate::{
    discovery::extension::DavLiveProperty,
    path::DavPath,
    ports::backend::{DavBackendError, DavEntityTag, DavLock, DavMetaData, DavProp},
    wire::multistatus::{DavMultiStatusError, DavMultiStatusLimits, dav_multistatus_bytes},
    wire::response::DavResponse,
    wire::xml::response::{
        DavErrorCondition, DavLockXml, DavMultiStatusItem, DavPropStat, dav_error_element,
    },
    wire::xml::{DavPropertyElement, DavPropfindRequest, DavXmlElement, DavXmlError},
};

mod elements;
mod resolve;

pub use resolve::{
    build_live_propfind_item, build_live_propfind_item_with_provider, live_property_protection,
    live_property_requirements,
};

/// Formats a DAV `creationdate` value as RFC 3339 UTC text.
#[must_use]
pub fn format_creation_date(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339()
}

/// The content and validator values of one resource, read once from its [`DavMetaData`] and the
/// snapshot's display name.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LiveMetadata<'a> {
    /// `DAV:creationdate` ([RFC 4918 §15.1](https://www.rfc-editor.org/rfc/rfc4918#section-15.1)).
    pub(crate) creation_date: Option<SystemTime>,
    /// `DAV:displayname` (§15.2).
    pub(crate) display_name: Option<&'a str>,
    /// `DAV:getcontentlanguage` (§15.3).
    pub(crate) content_language: Option<&'a str>,
    /// `DAV:getcontentlength` (§15.4), for a non-collection only.
    pub(crate) content_length: Option<u64>,
    /// `DAV:getcontenttype` (§15.5).
    pub(crate) content_type: Option<&'a str>,
    /// The bare entity-tag value of [`DavMetaData::etag`], rendered for `DAV:getetag` (§15.6)
    /// exactly as for the `ETag` header.
    pub(crate) etag: Option<&'a DavEntityTag>,
    /// `DAV:getlastmodified` (§15.7).
    pub(crate) last_modified: Option<SystemTime>,
}

impl<'a> LiveMetadata<'a> {
    /// Reads the values of `metadata`; `etag` is the value its [`DavMetaData::etag`] returned.
    pub(crate) fn read<M: DavMetaData>(
        metadata: Option<&'a M>,
        display_name: Option<&'a str>,
        etag: Option<&'a DavEntityTag>,
    ) -> Self {
        let Some(metadata) = metadata else {
            return Self {
                display_name,
                ..Self::default()
            };
        };
        let file = !metadata.is_dir();
        Self {
            creation_date: metadata.created(),
            display_name,
            content_language: metadata.content_language(),
            content_length: file.then(|| metadata.content_length()),
            // An empty media type is none, as for the `Content-Type` of a download.
            content_type: metadata.content_type().filter(|value| !value.is_empty()),
            etag,
            last_modified: metadata.modified(),
        }
    }
}

/// One RFC 4331 scope snapshot reused for both quota properties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavQuotaSnapshot {
    /// Bytes currently consumed inside the quota root.
    pub used_bytes: u64,
    /// `None` represents an infinite limit and omits `quota-available-bytes` from `propname`.
    pub available_bytes: Option<u64>,
}

/// RFC 5397 current principal value computed once for the request principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavCurrentPrincipal<'a> {
    /// Absolute HTTP(S) principal URL required by RFC 5397.
    Href(&'a str),
    /// RFC 5397 pseudo-principal used when no authenticated principal exists.
    Unauthenticated,
}

/// Value groups that a product adapter should fetch in one batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Each flag independently selects one protocol value group for a single batch fetch."
)]
pub struct DavLivePropertyRequirements {
    /// Standard RFC 4918 content and validator metadata is selected.
    pub metadata: bool,
    /// Lock discovery values are selected.
    pub locks: bool,
    /// Dead properties are selected.
    pub dead_properties: bool,
    /// RFC 4331 quota values are selected.
    pub quota: bool,
    /// RFC 5397 current-principal values are selected.
    pub current_principal: bool,
    /// RFC 6578 sync-token values are selected.
    pub sync_token: bool,
    /// RFC 5995 add-member values are selected.
    pub add_member: bool,
    /// Complex extension live-property XML values are selected.
    pub extension_values: bool,
}

/// The locks `DAV:lockdiscovery` lists for one resource
/// ([RFC 4918 §15.8](https://www.rfc-editor.org/rfc/rfc4918#section-15.8)): the product's
/// [`DavLock`] values, not rendered XML, so Forge renders each one as the LOCK response does,
/// with its seconds remaining as of `now`.
#[derive(Debug, Clone, Copy)]
pub struct DavActiveLocks<'a> {
    locks: &'a [DavLock],
    now: SystemTime,
    prefix: &'a str,
}

impl<'a> DavActiveLocks<'a> {
    /// The locks covering one resource, `now` from the lock port's
    /// [`DavLockSystem::now`](crate::ports::backend::DavLockSystem::now), and the mount prefix
    /// their roots render under.
    #[must_use]
    pub const fn new(locks: &'a [DavLock], now: SystemTime, prefix: &'a str) -> Self {
        Self { locks, now, prefix }
    }

    /// No locks.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            locks: &[],
            now: SystemTime::UNIX_EPOCH,
            prefix: "/",
        }
    }

    /// The locks listed.
    #[must_use]
    pub const fn locks(&self) -> &'a [DavLock] {
        self.locks
    }

    pub(crate) fn render(&self) -> Vec<DavLockXml> {
        self.locks
            .iter()
            .map(|lock| crate::methods::lock::active_lock(lock, self.now, self.prefix))
            .collect()
    }
}

/// Product-owned batch snapshot consumed by the property composer.
pub trait DavLivePropertyValueSnapshot: Send {
    /// The resource's metadata: the same [`DavMetaData`] the backend's ports return, so
    /// `DAV:getetag` and the `ETag` header come from one value
    /// ([RFC 4918 §15.6](https://www.rfc-editor.org/rfc/rfc4918#section-15.6)). The RFC 4918
    /// content and validator properties (§15.1, §15.3 to §15.7) read it. `None` defines none of
    /// them.
    type Metadata: DavMetaData;

    /// Returns the resource's metadata, when the product has it.
    fn metadata(&self) -> Option<&Self::Metadata>;

    /// Returns `DAV:displayname`
    /// ([RFC 4918 §15.2](https://www.rfc-editor.org/rfc/rfc4918#section-15.2)); the default
    /// reports none.
    fn display_name(&self) -> Option<&str> {
        None
    }

    /// Returns the resource's locks for `DAV:lockdiscovery`; the default contributes none.
    fn active_locks(&self) -> DavActiveLocks<'_> {
        DavActiveLocks::none()
    }

    /// Returns product-persisted dead properties; the default contributes none.
    fn dead_properties(&self) -> &[DavProp] {
        &[]
    }

    /// Returns quota values for this resource.
    ///
    /// A collection or mount root that advertises RFC 4331 quota support must provide this
    /// snapshot when `DAV:quota-used-bytes` is selected; omission is a typed product-boundary
    /// error rather than an absent property.
    fn quota(&self) -> Option<DavQuotaSnapshot> {
        None
    }

    /// Returns the RFC 5397 current principal; the default reports none.
    fn current_principal(&self) -> Option<DavCurrentPrincipal<'_>> {
        None
    }

    /// Returns the RFC 6578 sync token; the default reports none.
    fn sync_token(&self) -> Option<&str> {
        None
    }

    /// Returns the RFC 5995 add-member href; the default reports none.
    fn add_member_href(&self) -> Option<&str> {
        None
    }

    /// Supplies complex ACL, `DeltaV`, ordering, redirect, or binding property XML by typed ID.
    fn extension_value(&self, _property: DavLiveProperty) -> Option<&DavXmlElement> {
        None
    }
}

/// Batch product port used by the canonical live-property entrypoint.
pub trait DavLivePropertyProvider: Send + Sync {
    /// Product snapshot type carrying the batched values for one resource.
    type Values: DavLivePropertyValueSnapshot;

    /// Fetches all value groups named by `requirements` for one resource in one batch.
    ///
    /// # Errors
    ///
    /// Returns [`DavBackendError`] when the product lookup fails.
    fn live_property_values<'a>(
        &'a self,
        path: &'a DavPath,
        requirements: DavLivePropertyRequirements,
    ) -> impl Future<Output = Result<Self::Values, DavBackendError>> + Send + 'a;
}

/// Per-resource property composition bounds, independent of serialized response limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavPropertyMaterializationLimits {
    /// The most bytes of names, attribute values, text and stored XML in one response item.
    pub maximum_bytes: usize,
    /// Maximum number of properties retained per response item.
    pub maximum_properties: usize,
}

impl Default for DavPropertyMaterializationLimits {
    fn default() -> Self {
        Self {
            maximum_bytes: 64 * 1024 * 1024,
            maximum_properties: 4096,
        }
    }
}

/// Failure while rendering authoritative product values as `WebDAV` live properties.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavLivePropertyError {
    /// Property materialization exceeded the configured byte or item-count limit.
    #[error("WebDAV property materialization exceeds the configured limit")]
    LimitExceeded,
    /// A product value is not a valid representation of the live property.
    #[error("invalid representation for WebDAV live property {property:?}")]
    InvalidRepresentation {
        /// Live property whose value representation was rejected.
        property: DavLiveProperty,
    },
    /// An advertised live property has no product value for this resource.
    #[error("required WebDAV live property value is missing: {property:?}")]
    MissingRequiredValue {
        /// Live property whose value is missing.
        property: DavLiveProperty,
    },
}

/// Failure across the product batch port and property representation boundary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavLivePropertyEvaluationError {
    /// The product batch provider failed.
    #[error(transparent)]
    Backend(#[from] DavBackendError),
    /// Live-property rendering failed after values were fetched.
    #[error(transparent)]
    Property(#[from] DavLivePropertyError),
}

/// The outcome of one property in a PROPPATCH, as its `propstat` reports it.
///
/// A protected property is its own outcome, not a 403: only that refusal carries
/// `DAV:cannot-modify-protected-property`, so the reason travels typed from the plan to the
/// `propstat` and is never read back from a status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DavProppatchOutcome {
    /// The property is protected, so the client may not set or remove it: 403 with
    /// `DAV:cannot-modify-protected-property`
    /// ([RFC 4918 §9.2.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.2.1),
    /// [§16](https://www.rfc-editor.org/rfc/rfc4918#section-16)).
    Protected,
    /// Any other outcome, reported with its status and no precondition: 200 when the
    /// transaction applied, 424 for a property that failed because another did (§9.2.1), or a
    /// product's own refusal (a 403 "for reasons the server chooses not to specify", 409, 507).
    Status(StatusCode),
}

impl DavProppatchOutcome {
    /// The status of the property's `propstat`.
    #[must_use]
    pub const fn status(self) -> StatusCode {
        match self {
            Self::Protected => StatusCode::FORBIDDEN,
            Self::Status(status) => status,
        }
    }
}

/// Atomic PROPPATCH execution decision and per-property outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavProppatchAtomicPlan {
    /// Whether the product adapter should persist every requested property mutation.
    pub apply: bool,
    /// Outcome of each property in request order.
    pub outcomes: Vec<DavProppatchOutcome>,
}

/// Whether a PROPPATCH may write one property (RFC 4918 §9.2: a protected property makes the
/// whole request fail).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavPropertyProtection {
    /// The property cannot be written: `403` with `cannot-modify-protected-property`.
    Protected,
    /// Nothing stops the write.
    Writable,
}

/// Selects the RFC 4918 atomic PROPPATCH outcomes from product-owned protection decisions.
///
/// When any property is protected, that property is [`DavProppatchOutcome::Protected`] and every
/// other one fails with `424`. If none are protected, every property receives `200` and the
/// adapter may apply the entire transaction.
pub fn plan_atomic_proppatch(
    protection: impl IntoIterator<Item = DavPropertyProtection>,
) -> DavProppatchAtomicPlan {
    let protection = protection.into_iter().collect::<Vec<_>>();
    let has_protected = protection.contains(&DavPropertyProtection::Protected);
    let outcomes = protection
        .into_iter()
        .map(|protection| match (has_protected, protection) {
            (false, _) => DavProppatchOutcome::Status(StatusCode::OK),
            (true, DavPropertyProtection::Protected) => DavProppatchOutcome::Protected,
            (true, DavPropertyProtection::Writable) => {
                DavProppatchOutcome::Status(StatusCode::FAILED_DEPENDENCY)
            }
        })
        .collect();
    DavProppatchAtomicPlan {
        apply: !has_protected,
        outcomes,
    }
}

/// Builds one PROPPATCH multistatus item, one `propstat` per distinct outcome.
///
/// Protected properties and properties refused with a bare 403 are separate `propstat` groups:
/// only the first carries `DAV:cannot-modify-protected-property`.
pub fn build_proppatch_item(
    href: String,
    outcomes: impl IntoIterator<Item = (DavProppatchOutcome, DavXmlElement)>,
) -> DavMultiStatusItem {
    let mut groups = BTreeMap::<DavProppatchOutcome, Vec<DavPropertyElement>>::new();
    for (outcome, property) in outcomes {
        groups.entry(outcome).or_default().push(property.into());
    }
    DavMultiStatusItem::properties(
        href,
        groups
            .into_iter()
            .map(|(outcome, properties)| DavPropStat {
                status: outcome.status().as_u16(),
                properties,
                error: matches!(outcome, DavProppatchOutcome::Protected)
                    .then_some(DavErrorCondition::CannotModifyProtectedProperty),
            })
            .collect(),
    )
}

/// Builds the 207 XML response for PROPFIND or PROPPATCH items.
///
/// # Errors
///
/// Returns [`DavMultiStatusError`] when the property response exceeds default limits.
pub fn property_multistatus_response(
    items: Vec<DavMultiStatusItem>,
) -> Result<DavResponse, DavMultiStatusError> {
    property_multistatus_response_with_limits(items, DavMultiStatusLimits::default())
}

/// Builds a bounded 207 XML response with product-configured Multi-Status limits.
///
/// # Errors
///
/// Returns [`DavMultiStatusError`] when the property response exceeds supplied limits.
pub fn property_multistatus_response_with_limits(
    items: Vec<DavMultiStatusItem>,
    limits: DavMultiStatusLimits,
) -> Result<DavResponse, DavMultiStatusError> {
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

/// Maps PROPFIND XML failures to their protocol response.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the PROPFIND error response cannot be encoded.
pub fn propfind_xml_error_response(error: DavXmlError) -> Result<DavResponse, DavXmlError> {
    xml_request_error_response(error, "Invalid PROPFIND body")
}

/// Maps PROPPATCH XML failures to their protocol response.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the PROPPATCH error response cannot be encoded.
pub fn proppatch_xml_error_response(error: DavXmlError) -> Result<DavResponse, DavXmlError> {
    xml_request_error_response(error, "Invalid PROPPATCH body")
}

/// Builds the RFC 4918 finite-depth precondition response.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the finite-depth error response cannot be encoded.
pub fn propfind_finite_depth_response() -> Result<DavResponse, DavXmlError> {
    xml_document_response(
        StatusCode::FORBIDDEN,
        &dav_error_element(&DavErrorCondition::PropfindFiniteDepth),
    )
}

/// Returns a stable label for protocol metrics and tracing.
#[must_use]
pub const fn propfind_request_label(request: &DavPropfindRequest) -> &'static str {
    match request {
        DavPropfindRequest::AllProp { .. } => "allprop",
        DavPropfindRequest::PropName => "propname",
        DavPropfindRequest::Prop(_) => "prop",
    }
}

fn propstat_groups(
    ok: Vec<DavPropertyElement>,
    missing: Vec<DavPropertyElement>,
) -> Vec<DavPropStat> {
    let mut groups = Vec::with_capacity(2);
    if !ok.is_empty() {
        groups.push(DavPropStat {
            status: 200,
            properties: ok,
            error: None,
        });
    }
    if !missing.is_empty() {
        groups.push(DavPropStat {
            status: 404,
            properties: missing,
            error: None,
        });
    }
    groups
}
