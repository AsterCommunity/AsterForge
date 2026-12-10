//! Product-neutral `WebDAV` XML response grammar.

use std::time::Duration;

use aster_forge_xml::{XML_NAMESPACE_URI, is_valid_xml_local_name};

use crate::{
    path::encode_href,
    ports::backend::DavLockScope,
    wire::headers::DavTreeDepth,
    wire::xml::{
        DavPropertyElement, DavRequestedProperty, DavXmlElement, DavXmlFragment, DavXmlNode,
    },
};

/// One `<D:propstat>` group in a multistatus response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavPropStat {
    /// HTTP status applying to every property in this group.
    pub status: u16,
    /// Ordered property elements.
    pub properties: Vec<DavPropertyElement>,
    /// Optional precondition carried as `<D:error>` in this propstat
    /// (RFC 4918 §14.5 allows `error` in a propstat; #661 uses it for the
    /// 403 protected-property group).
    pub error: Option<DavErrorCondition>,
}

impl DavPropStat {
    #[must_use]
    pub fn new(status: u16, properties: Vec<DavPropertyElement>) -> Self {
        Self { status, properties, error: None }
    }

    #[must_use]
    pub fn with_error(mut self, error: DavErrorCondition) -> Self {
        self.error = Some(error);
        self
    }
}

/// `WebDAV` precondition or postcondition carried inside `<D:error>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavErrorCondition {
    /// RFC 4918 `no-external-entities` precondition.
    NoExternalEntities,
    /// RFC 4918 `lock-token-submitted` precondition.
    LockTokenSubmitted {
        /// Encoded resource href whose token must be submitted.
        href: String,
    },
    /// RFC 4918 `no-conflicting-lock` precondition.
    NoConflictingLock {
        /// Encoded root of the lock that conflicts with the requested one.
        href: String,
    },
    /// RFC 4918 `lock-token-matches-request-uri` precondition.
    LockTokenMatchesRequestUri,
    /// RFC 4918 `propfind-finite-depth` precondition.
    PropfindFiniteDepth,
    /// RFC 3253 checked-in content mutation precondition.
    CannotModifyVersionControlledContent,
    /// RFC 3253 checked-in dead-property mutation precondition.
    CannotModifyVersionControlledProperty,
    /// RFC 3253 immutable version mutation precondition.
    CannotModifyVersion,
    /// RFC 3253 immutable version rename precondition.
    CannotRenameVersion,
    /// RFC 3253 optional immutable version delete precondition.
    NoVersionDelete,
    /// RFC 4331 `quota-not-exceeded` precondition: "the request MUST NOT cause the allocated quota
    /// to be exceeded" ([§6](https://www.rfc-editor.org/rfc/rfc4331#section-6)).
    QuotaNotExceeded,
    /// RFC 3253 §1.6 / RFC 4331 §3–§4 `cannot-modify-protected-property`
    /// precondition: a PROPPATCH tried to set a protected live property
    /// (including the quota properties). Carried by the 403 `propstat`.
    CannotModifyProtectedProperty,
}

/// One `<D:response>` entry in a multistatus response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMultiStatusItem {
    /// Encoded resource href.
    pub href: String,
    /// Resource-wide status, used by COPY/MOVE/DELETE failures.
    pub status: Option<u16>,
    /// Property status groups, used by PROPFIND and PROPPATCH.
    pub propstats: Vec<DavPropStat>,
    /// Optional `WebDAV` condition accompanying the resource status.
    pub error: Option<DavErrorCondition>,
}

impl DavMultiStatusItem {
    /// Creates a property response entry.
    #[must_use]
    pub fn properties(href: impl Into<String>, propstats: Vec<DavPropStat>) -> Self {
        Self {
            href: href.into(),
            status: None,
            propstats,
            error: None,
        }
    }

    /// Creates a resource-wide status response entry.
    #[must_use]
    pub fn status(href: impl Into<String>, status: u16) -> Self {
        Self {
            href: href.into(),
            status: Some(status),
            propstats: Vec::new(),
            error: None,
        }
    }

    /// Attaches a `WebDAV` error condition.
    #[must_use]
    pub fn with_error(mut self, error: DavErrorCondition) -> Self {
        self.error = Some(error);
        self
    }
}

/// One `DAV:activelock`, built only by
/// [`active_lock`](crate::methods::lock::active_lock) from a stored lock and the lock port's
/// clock, so every rendering of a lock agrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DavLockXml {
    /// Raw lock token; the XML writer percent-encodes it for the href.
    pub(crate) token: String,
    /// The stored `DAV:owner` element.
    pub(crate) owner: Option<DavXmlFragment>,
    /// Time remaining, or `None` for `Infinite`.
    pub(crate) timeout: Option<Duration>,
    /// Exclusive or shared.
    pub(crate) scope: DavLockScope,
    /// `0` or `infinity`.
    pub(crate) depth: DavTreeDepth,
    /// Encoded href of the lock root.
    pub(crate) root_href: String,
}

/// Creates a `DAV:` element using the conventional `D` prefix.
#[must_use]
pub fn dav_element(local_name: &str) -> DavXmlElement {
    DavXmlElement::dav(local_name)
}

/// Creates a `DAV:` element containing one text node.
#[must_use]
pub fn dav_text_element(local_name: &str, text: impl Into<String>) -> DavXmlElement {
    let mut element = dav_element(local_name);
    element.children.push(DavXmlNode::Text(text.into()));
    element
}

/// Creates an empty property element using its expanded name and preferred prefix.
#[must_use]
pub fn dav_property_name_element(name: &DavRequestedProperty) -> DavXmlElement {
    property_element(name, None)
}

/// Creates a property element containing one text node.
#[must_use]
pub fn dav_property_text_element(
    name: &DavRequestedProperty,
    text: impl Into<String>,
) -> DavXmlElement {
    property_element(name, Some(DavXmlNode::Text(text.into())))
}

/// Creates a property element containing one child element.
#[must_use]
pub fn dav_property_child_element(
    name: &DavRequestedProperty,
    child: DavXmlElement,
) -> DavXmlElement {
    property_element(name, Some(DavXmlNode::Element(child)))
}

/// Creates a complete `<D:error>` document.
#[must_use]
pub fn dav_error_element(condition: &DavErrorCondition) -> DavXmlElement {
    let mut error = dav_element("error");
    declare_dav_namespace(&mut error);
    error
        .children
        .push(DavXmlNode::Element(error_condition_element(condition)));
    error
}

/// Creates the RFC 4918 `supportedlock` property value.
#[must_use]
pub fn dav_supported_lock_element() -> DavXmlElement {
    let mut supported = dav_element("supportedlock");
    for scope in ["exclusive", "shared"] {
        let mut entry = dav_element("lockentry");
        let mut lockscope = dav_element("lockscope");
        lockscope
            .children
            .push(DavXmlNode::Element(dav_element(scope)));
        entry.children.push(DavXmlNode::Element(lockscope));
        let mut locktype = dav_element("locktype");
        locktype
            .children
            .push(DavXmlNode::Element(dav_element("write")));
        entry.children.push(DavXmlNode::Element(locktype));
        supported.children.push(DavXmlNode::Element(entry));
    }
    supported
}

/// Creates the RFC 4918 `lockdiscovery` property value.
pub(crate) fn dav_lock_discovery_element(locks: &[DavLockXml]) -> DavXmlElement {
    let mut discovery = dav_element("lockdiscovery");
    discovery.children.extend(
        locks
            .iter()
            .map(active_lock_element)
            .map(DavXmlNode::Element),
    );
    discovery
}

/// Creates a complete LOCK response `<D:prop>` document.
pub(crate) fn dav_lock_response_element(locks: &[DavLockXml]) -> DavXmlElement {
    let mut prop = dav_element("prop");
    declare_dav_namespace(&mut prop);
    prop.children
        .push(DavXmlNode::Element(dav_lock_discovery_element(locks)));
    prop
}

/// `Second-N` of a remaining time ([RFC 4918 §10.7](https://www.rfc-editor.org/rfc/rfc4918#section-10.7)):
/// rounded up, so a lock that still holds never shows `Second-0`, and at most `2^32-1` ("MUST NOT
/// be greater than 2^32-1"), whatever expiry the product stored.
fn timeout_seconds(remaining: Duration) -> String {
    let seconds = remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() > 0))
        .min(u64::from(u32::MAX));
    format!("Second-{seconds}")
}

fn active_lock_element(lock: &DavLockXml) -> DavXmlElement {
    let mut active = dav_element("activelock");
    let mut lockscope = dav_element("lockscope");
    lockscope
        .children
        .push(DavXmlNode::Element(dav_element(match lock.scope {
            DavLockScope::Shared => "shared",
            DavLockScope::Exclusive => "exclusive",
        })));
    active.children.push(DavXmlNode::Element(lockscope));

    let mut locktype = dav_element("locktype");
    locktype
        .children
        .push(DavXmlNode::Element(dav_element("write")));
    active.children.push(DavXmlNode::Element(locktype));
    active.children.push(DavXmlNode::Element(dav_text_element(
        "depth",
        match lock.depth {
            // RFC 4918 §14.4: `depth` is "0", "1" or "infinity".
            DavTreeDepth::Infinity => "infinity",
            DavTreeDepth::Zero => "0",
        },
    )));
    if let Some(owner) = &lock.owner {
        active.children.push(DavXmlNode::Fragment(owner.clone()));
    }
    active.children.push(DavXmlNode::Element(dav_text_element(
        "timeout",
        lock.timeout
            .map_or_else(|| "Infinite".to_owned(), timeout_seconds),
    )));

    let mut token = dav_element("locktoken");
    token.children.push(DavXmlNode::Element(dav_text_element(
        "href",
        encode_href(&lock.token),
    )));
    active.children.push(DavXmlNode::Element(token));

    let mut lockroot = dav_element("lockroot");
    lockroot.children.push(DavXmlNode::Element(dav_text_element(
        "href",
        lock.root_href.clone(),
    )));
    active.children.push(DavXmlNode::Element(lockroot));
    active
}

fn error_condition_element(condition: &DavErrorCondition) -> DavXmlElement {
    let (name, href) = error_condition_parts(condition);
    let mut element = dav_element(name);
    if let Some(href) = href {
        element
            .children
            .push(DavXmlNode::Element(dav_text_element("href", href)));
    }
    element
}

pub(crate) fn error_condition_parts(condition: &DavErrorCondition) -> (&'static str, Option<&str>) {
    match condition {
        DavErrorCondition::NoExternalEntities => ("no-external-entities", None),
        DavErrorCondition::LockTokenSubmitted { href } => {
            ("lock-token-submitted", Some(href.as_str()))
        }
        DavErrorCondition::NoConflictingLock { href } => {
            ("no-conflicting-lock", Some(href.as_str()))
        }
        DavErrorCondition::LockTokenMatchesRequestUri => ("lock-token-matches-request-uri", None),
        DavErrorCondition::PropfindFiniteDepth => ("propfind-finite-depth", None),
        DavErrorCondition::CannotModifyVersionControlledContent => {
            ("cannot-modify-version-controlled-content", None)
        }
        DavErrorCondition::CannotModifyVersionControlledProperty => {
            ("cannot-modify-version-controlled-property", None)
        }
        DavErrorCondition::CannotModifyVersion => ("cannot-modify-version", None),
        DavErrorCondition::CannotRenameVersion => ("cannot-rename-version", None),
        DavErrorCondition::NoVersionDelete => ("no-version-delete", None),
        DavErrorCondition::QuotaNotExceeded => ("quota-not-exceeded", None),
        DavErrorCondition::CannotModifyProtectedProperty => {
            ("cannot-modify-protected-property", None)
        }
    }
}

fn declare_dav_namespace(element: &mut DavXmlElement) {
    element
        .attributes
        .insert("xmlns:D".to_owned(), "DAV:".to_owned());
}

fn property_element(name: &DavRequestedProperty, child: Option<DavXmlNode>) -> DavXmlElement {
    let in_xml_namespace = name.namespace.as_deref() == Some(XML_NAMESPACE_URI);
    let prefix = if in_xml_namespace {
        "xml"
    } else {
        name.prefix
            .as_deref()
            .filter(|prefix| !matches!(*prefix, "xml" | "xmlns") && is_valid_xml_local_name(prefix))
            .unwrap_or_else(|| default_property_prefix(name.namespace.as_deref()))
    };
    let tag = if name.namespace.is_some() {
        format!("{prefix}:{}", name.name)
    } else {
        name.name.clone()
    };
    let mut element = DavXmlElement::new(&tag);
    element.namespace.clone_from(&name.namespace);
    if let Some(namespace) = &name.namespace
        && !in_xml_namespace
        && (namespace != "DAV:" || prefix != "D")
    {
        element
            .attributes
            .insert(format!("xmlns:{prefix}"), namespace.clone());
    }
    if let Some(child) = child {
        element.children.push(child);
    }
    element
}

fn default_property_prefix(namespace: Option<&str>) -> &str {
    match namespace {
        Some("DAV:") => "D",
        Some(_) => "A",
        None => "",
    }
}
