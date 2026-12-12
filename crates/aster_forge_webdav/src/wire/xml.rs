//! `WebDAV` XML grammar and representation boundary.
//!
//! The concrete XML implementation is intentionally private to this module. Products consume
//! WebDAV-specific request models, [`DavXmlFragment`] for client XML they store, and
//! [`DavXmlElement`] for XML the server composes, instead of depending on an XML crate.
//!
//! [`response`] holds the `DAV:` response grammar the server composes.

use std::collections::BTreeMap;

use aster_forge_xml::{
    BorrowedDocument, ElementRef, NodeRef, ParseOptions, Whitespace, XML_NAMESPACE_URI, XmlError,
    XmlSafetyError, XmlSafetyPolicy, XmlStreamWriter, is_valid_xml_local_name,
    is_valid_xml_namespace_name,
};

use crate::methods::deltav::{DavExpandPropertySelection, DavParsedReport};
use crate::ports::backend::DavLockScope;

mod fragment;
pub mod response;
mod write;

pub use fragment::{DavPropertyElement, DavXmlFragment};
pub(crate) use write::{
    DavComposeError, NamespaceScope, response_write_options, write_element, write_property,
};

const DAV_NAMESPACE: &str = "DAV:";

/// The deepest nesting accepted in a request body.
pub(crate) const REQUEST_XML_MAX_DEPTH: usize = 32;

/// The most elements accepted in a request body.
pub(crate) const REQUEST_XML_MAX_ELEMENTS: usize = 10_000;

/// XML failure returned by the `WebDAV` grammar boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavXmlError {
    /// The document declares a DTD or entity.
    #[error("XML external entity declarations are not allowed")]
    ExternalEntity,
    /// The document exceeds the configured nesting depth.
    #[error("XML nesting depth exceeds the configured limit")]
    TooDeep,
    /// The request XML exceeds an input, element count or decoded-text size limit.
    #[error("XML input exceeds the configured size limit")]
    TooLarge,
    /// The document is malformed or is not a single-root document.
    #[error("malformed XML input")]
    Malformed,
    /// The document is well-formed XML but violates the method grammar.
    #[error("invalid WebDAV XML grammar")]
    InvalidGrammar,
}

impl From<XmlSafetyError> for DavXmlError {
    fn from(error: XmlSafetyError) -> Self {
        match error {
            XmlSafetyError::ExternalEntity => Self::ExternalEntity,
            XmlSafetyError::TooDeep => Self::TooDeep,
            XmlSafetyError::InputTooLarge
            | XmlSafetyError::TooManyElements
            | XmlSafetyError::TextTooLarge => Self::TooLarge,
            XmlSafetyError::InvalidPolicy
            | XmlSafetyError::OutputTooLarge
            | XmlSafetyError::TooManyNamespaces
            | XmlSafetyError::TooManyAttributes
            | XmlSafetyError::TooManyEvents
            | XmlSafetyError::InvalidEncoding
            | XmlSafetyError::Malformed => Self::Malformed,
        }
    }
}

/// Content of an element that the server composes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavXmlNode {
    /// Child element.
    Element(DavXmlElement),
    /// Escaped character data.
    Text(String),
    /// Client XML, written as it is.
    Fragment(DavXmlFragment),
}

/// An element that the server composes for a response.
///
/// It is never built from client XML: LOCK owners and dead property values are
/// [`DavXmlFragment`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavXmlElement {
    /// Local element name.
    pub name: String,
    /// Lexical prefix, when present.
    pub prefix: Option<String>,
    /// Resolved namespace URI, when present.
    pub namespace: Option<String>,
    /// In-scope namespace declarations keyed by prefix; an empty key is the default namespace.
    pub namespaces: BTreeMap<String, String>,
    /// Element attributes in their lexical form.
    pub attributes: BTreeMap<String, String>,
    /// Ordered child content.
    pub children: Vec<DavXmlNode>,
}

impl DavXmlElement {
    /// Creates an element from a lexical `QName` such as `D:href`.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let (prefix, local_name) = name
            .split_once(':')
            .map_or((None, name), |(prefix, local)| {
                (Some(prefix.to_owned()), local)
            });
        Self {
            name: local_name.to_owned(),
            prefix,
            namespace: None,
            namespaces: BTreeMap::new(),
            attributes: BTreeMap::new(),
            children: Vec::new(),
        }
    }

    /// Creates a `DAV:` element using the conventional `D` prefix.
    #[must_use]
    pub fn dav(local_name: &str) -> Self {
        let mut element = Self::new(&format!("D:{local_name}"));
        element.namespace = Some(DAV_NAMESPACE.to_owned());
        element
    }

    /// Serializes the element as UTF-8 XML bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DavXmlError`] when the element cannot be serialized as valid XML.
    pub fn to_bytes(&self) -> Result<Vec<u8>, DavXmlError> {
        let mut writer = XmlStreamWriter::with_options(Vec::new(), response_write_options())
            .map_err(|error| map_forge_xml_error(&error))?;
        write_element(&mut writer, self, &mut NamespaceScope::default()).map_err(|error| {
            error
                .xml()
                .map_or(DavXmlError::Malformed, map_forge_xml_error)
        })?;
        writer.finish().map_err(|error| map_forge_xml_error(&error))
    }

    /// Iterates over the direct child elements that the server composed.
    pub fn child_elements(&self) -> impl Iterator<Item = &Self> {
        self.children.iter().filter_map(|child| match child {
            DavXmlNode::Element(element) => Some(element),
            DavXmlNode::Text(_) | DavXmlNode::Fragment(_) => None,
        })
    }

    /// Returns the concatenated direct text.
    #[must_use]
    pub fn text(&self) -> Option<String> {
        let text = self
            .children
            .iter()
            .filter_map(|child| match child {
                DavXmlNode::Text(text) => Some(text.as_str()),
                DavXmlNode::Element(_) | DavXmlNode::Fragment(_) => None,
            })
            .collect::<String>();
        (!text.is_empty()).then_some(text)
    }

    /// Returns the length of the names, values and text in the whole element. A namespace name
    /// counts where it is declared.
    pub(crate) fn content_bytes(&self) -> usize {
        let mut bytes = 0usize;
        let mut pending = vec![self];
        while let Some(element) = pending.pop() {
            let names = std::iter::once(&element.name).chain(&element.prefix);
            let strings = names.chain(
                element
                    .namespaces
                    .iter()
                    .chain(&element.attributes)
                    .flat_map(|(key, value)| [key, value]),
            );
            bytes = strings.fold(bytes, |bytes, value| bytes.saturating_add(value.len()));
            for child in &element.children {
                match child {
                    DavXmlNode::Element(child) => pending.push(child),
                    DavXmlNode::Text(text) => bytes = bytes.saturating_add(text.len()),
                    DavXmlNode::Fragment(fragment) => {
                        bytes = bytes.saturating_add(fragment.as_str().len());
                    }
                }
            }
        }
        bytes
    }
}

/// Property name selected by PROPFIND.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavRequestedProperty {
    /// Local property name.
    pub name: String,
    /// Resolved namespace URI.
    pub namespace: Option<String>,
    /// Client-supplied lexical prefix.
    pub prefix: Option<String>,
}

/// Parsed PROPFIND request selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavPropfindRequest {
    /// All live/dead properties plus optional explicit properties.
    AllProp {
        /// Additional requested properties.
        include: Vec<DavRequestedProperty>,
    },
    /// Property names without values.
    PropName,
    /// Explicit property selection.
    Prop(Vec<DavRequestedProperty>),
}

/// The instruction of one PROPPATCH operation (RFC 4918 §14.23, §14.26).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavPropertyPatchAction {
    /// `DAV:set`: store the value.
    Set,
    /// `DAV:remove`: remove the property. Its element carries the name only.
    Remove,
}

/// One ordered PROPPATCH operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavPropertyPatchRequest {
    /// Set or remove.
    pub action: DavPropertyPatchAction,
    /// The property element: its name, and for [`DavPropertyPatchAction::Set`] its value.
    pub property: DavXmlFragment,
}

/// Parsed LOCK creation body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavLockRequestBody {
    /// Requested lock scope.
    pub scope: DavLockScope,
    /// The `DAV:owner` element, to store with the lock and return in `lockdiscovery`.
    pub owner: Option<DavXmlFragment>,
}

/// Parses a PROPFIND body. An absent body selects `allprop`.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the body is unsafe or violates PROPFIND grammar.
pub fn parse_propfind_request(body: &[u8]) -> Result<DavPropfindRequest, DavXmlError> {
    if body.is_empty() {
        return Ok(DavPropfindRequest::AllProp {
            include: Vec::new(),
        });
    }
    let document = parse_document(body)?;
    let root = document.root();
    if !is_dav_element(root, "propfind") {
        return Err(DavXmlError::InvalidGrammar);
    }
    require_element_content(root)?;

    let mut kind = None;
    let mut include = Vec::new();
    let mut include_seen = false;
    for child in root.child_elements() {
        if is_dav_element(child, "propname") {
            if kind.is_some() {
                return Err(DavXmlError::InvalidGrammar);
            }
            require_element_content(child)?;
            kind = Some(DavPropfindRequest::PropName);
        } else if is_dav_element(child, "allprop") {
            if kind.is_some() {
                return Err(DavXmlError::InvalidGrammar);
            }
            require_element_content(child)?;
            kind = Some(DavPropfindRequest::AllProp {
                include: Vec::new(),
            });
        } else if is_dav_element(child, "include") {
            if include_seen {
                return Err(DavXmlError::InvalidGrammar);
            }
            include_seen = true;
            require_property_names(child)?;
            include.extend(collect_requested_properties(
                child,
                XmlSafetyPolicy::untrusted().max_input_bytes,
            )?);
        } else if is_dav_element(child, "prop") {
            if kind.is_some() {
                return Err(DavXmlError::InvalidGrammar);
            }
            require_property_names(child)?;
            kind = Some(DavPropfindRequest::Prop(collect_requested_properties(
                child,
                XmlSafetyPolicy::untrusted().max_input_bytes,
            )?));
        }
    }

    match kind {
        Some(DavPropfindRequest::AllProp { .. }) => Ok(DavPropfindRequest::AllProp { include }),
        Some(kind) if !include_seen => Ok(kind),
        _ => Err(DavXmlError::InvalidGrammar),
    }
}

/// Parses an ordered PROPPATCH request.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the body is unsafe or violates PROPPATCH grammar.
pub fn parse_proppatch_request(body: &[u8]) -> Result<Vec<DavPropertyPatchRequest>, DavXmlError> {
    let document = parse_document(body)?;
    let root = document.root();
    if !is_dav_element(root, "propertyupdate") {
        return Err(DavXmlError::InvalidGrammar);
    }
    require_element_content(root)?;
    let mut patches = Vec::new();
    let mut remaining_bytes = XmlSafetyPolicy::untrusted().max_input_bytes;
    for update in root.child_elements() {
        let action = if is_dav_element(update, "set") {
            DavPropertyPatchAction::Set
        } else if is_dav_element(update, "remove") {
            DavPropertyPatchAction::Remove
        } else {
            // RFC 4918 section 17: unknown extension elements are ignored with their subtree.
            continue;
        };
        require_element_content(update)?;
        let prop_container =
            unique_dav_child(update, "prop")?.ok_or(DavXmlError::InvalidGrammar)?;
        require_element_content(prop_container)?;
        for property in prop_container.child_elements() {
            if action == DavPropertyPatchAction::Remove {
                require_property_name(property)?;
            }
            patches.push(DavPropertyPatchRequest {
                action,
                property: DavXmlFragment::from_request(property, &mut remaining_bytes)?,
            });
        }
    }
    if patches.is_empty() {
        return Err(DavXmlError::InvalidGrammar);
    }
    Ok(patches)
}

/// Parses a LOCK creation body.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the body is unsafe or violates LOCK creation grammar.
pub fn parse_lock_request(body: &[u8]) -> Result<DavLockRequestBody, DavXmlError> {
    let document = parse_document(body)?;
    let root = document.root();
    if !is_dav_element(root, "lockinfo") {
        return Err(DavXmlError::InvalidGrammar);
    }
    require_element_content(root)?;
    let mut scope = None;
    let mut write_lock = false;
    let mut owner = None;
    for child in root.child_elements() {
        if is_dav_element(child, "lockscope") {
            if scope.is_some() {
                return Err(DavXmlError::InvalidGrammar);
            }
            require_element_content(child)?;
            let exclusive_scope = unique_dav_child(child, "exclusive")?;
            let shared_scope = unique_dav_child(child, "shared")?;
            let (selected_scope, selected) = match (exclusive_scope, shared_scope) {
                (Some(element), None) => (element, DavLockScope::Exclusive),
                (None, Some(element)) => (element, DavLockScope::Shared),
                (Some(_), Some(_)) | (None, None) => return Err(DavXmlError::InvalidGrammar),
            };
            require_element_content(selected_scope)?;
            scope = Some(selected);
        } else if is_dav_element(child, "locktype") {
            if write_lock {
                return Err(DavXmlError::InvalidGrammar);
            }
            require_element_content(child)?;
            let write = unique_dav_child(child, "write")?.ok_or(DavXmlError::InvalidGrammar)?;
            require_element_content(write)?;
            write_lock = true;
        } else if is_dav_element(child, "owner") {
            if owner.is_some() {
                return Err(DavXmlError::InvalidGrammar);
            }
            owner = Some(DavXmlFragment::from_request(
                child,
                &mut XmlSafetyPolicy::untrusted().max_input_bytes,
            )?);
        }
    }
    match (scope, write_lock) {
        (Some(scope), true) => Ok(DavLockRequestBody { scope, owner }),
        _ => Err(DavXmlError::InvalidGrammar),
    }
}

pub(crate) fn parse_report_request(
    body: &[u8],
    maximum_input_bytes: usize,
    maximum_xml_depth: usize,
    maximum_selection_depth: usize,
    maximum_selection_properties: usize,
) -> Result<DavParsedReport, DavXmlError> {
    let options = webdav_parse_options()
        .max_size(maximum_input_bytes)
        .max_depth(maximum_xml_depth);
    let document = parse_document_with_options(body, &options)?;
    let root = document.root();
    if is_dav_element(root, "version-tree") {
        return Ok(DavParsedReport::VersionTree(parse_version_tree_prop(
            root,
            maximum_input_bytes,
        )?));
    }
    if is_dav_element(root, "expand-property") {
        return Ok(DavParsedReport::ExpandProperty(parse_expand_property(
            root,
            maximum_selection_depth,
            maximum_selection_properties,
        )?));
    }
    Ok(DavParsedReport::Other(requested_property(root)))
}

/// Validates an optional RFC 3253 VERSION-CONTROL request body.
pub(crate) fn parse_version_control_request(body: &[u8]) -> Result<(), DavXmlError> {
    if body.is_empty() {
        return Ok(());
    }
    let document = parse_document(body)?;
    if !is_dav_element(document.root(), "version-control") {
        return Err(DavXmlError::InvalidGrammar);
    }
    // RFC 3253 section 3.5 declares DAV:version-control as ANY. The complete document has
    // already passed the shared WebDAV safety policy, so extensions and mixed content are kept.
    Ok(())
}

fn parse_document(bytes: &[u8]) -> Result<BorrowedDocument<'_>, DavXmlError> {
    // The Forge parser applies the WebDAV safety policy while building its source-backed arena.
    // A separate validator pass here would scan every request twice.
    BorrowedDocument::parse_with_options(bytes, &webdav_parse_options())
        .map_err(|error| map_forge_xml_error(&error))
}

fn parse_document_with_options<'a>(
    bytes: &'a [u8],
    options: &ParseOptions,
) -> Result<BorrowedDocument<'a>, DavXmlError> {
    BorrowedDocument::parse_with_options(bytes, options)
        .map_err(|error| map_forge_xml_error(&error))
}

fn is_dav_element<S: AsRef<[u8]>>(element: ElementRef<'_, S>, local_name: &str) -> bool {
    element.name() == local_name && element.namespace() == Some(DAV_NAMESPACE)
}

fn parse_version_tree_prop<S: AsRef<[u8]>>(
    root: ElementRef<'_, S>,
    maximum_copy_bytes: usize,
) -> Result<Option<Vec<DavRequestedProperty>>, DavXmlError> {
    require_element_content(root)?;
    if let Some(prop) = unique_dav_child(root, "prop")? {
        require_property_names(prop)?;
        return Ok(Some(collect_requested_properties(
            prop,
            maximum_copy_bytes,
        )?));
    }
    Ok(None)
}

fn parse_expand_property<S: AsRef<[u8]>>(
    root: ElementRef<'_, S>,
    maximum_depth: usize,
    maximum_properties: usize,
) -> Result<Vec<DavExpandPropertySelection>, DavXmlError> {
    require_element_content(root)?;
    if root
        .child_elements()
        .any(|child| !is_dav_element(child, "property"))
    {
        return Err(DavXmlError::InvalidGrammar);
    }
    let mut count = 0usize;
    root.child_elements()
        .filter(|child| is_dav_element(*child, "property"))
        .map(|property| {
            parse_expand_property_selection(
                property,
                1,
                maximum_depth,
                maximum_properties,
                &mut count,
            )
        })
        .collect()
}

fn parse_expand_property_selection<S: AsRef<[u8]>>(
    property: ElementRef<'_, S>,
    depth: usize,
    maximum_depth: usize,
    maximum_properties: usize,
    count: &mut usize,
) -> Result<DavExpandPropertySelection, DavXmlError> {
    if depth > maximum_depth {
        return Err(DavXmlError::TooDeep);
    }
    *count = count.checked_add(1).ok_or(DavXmlError::TooLarge)?;
    if *count > maximum_properties {
        return Err(DavXmlError::TooLarge);
    }
    require_element_content(property)?;
    if property
        .child_elements()
        .any(|child| !is_dav_element(child, "property"))
    {
        return Err(DavXmlError::InvalidGrammar);
    }
    let name = property
        .attribute("name")
        .filter(|name| is_valid_xml_local_name(name))
        .ok_or(DavXmlError::InvalidGrammar)?;
    let namespace = property.attribute("namespace").unwrap_or(DAV_NAMESPACE);
    if namespace.is_empty() || !is_valid_xml_namespace_name(namespace) {
        return Err(DavXmlError::InvalidGrammar);
    }
    let nested = property
        .child_elements()
        .filter(|child| is_dav_element(*child, "property"))
        .map(|child| {
            parse_expand_property_selection(
                child,
                // At most `maximum_depth` (checked on entry), so this never saturates.
                depth.saturating_add(1),
                maximum_depth,
                maximum_properties,
                count,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DavExpandPropertySelection {
        property: DavRequestedProperty {
            name: name.to_owned(),
            namespace: Some(namespace.to_owned()),
            prefix: (namespace == XML_NAMESPACE_URI).then(|| "xml".to_owned()),
        },
        nested,
    })
}

fn unique_dav_child<'document, S: AsRef<[u8]>>(
    parent: ElementRef<'document, S>,
    local_name: &str,
) -> Result<Option<ElementRef<'document, S>>, DavXmlError> {
    let mut selected = None;
    for child in parent.child_elements() {
        if is_dav_element(child, local_name) {
            if selected.is_some() {
                return Err(DavXmlError::InvalidGrammar);
            }
            selected = Some(child);
        }
    }
    Ok(selected)
}

fn require_element_content<S: AsRef<[u8]>>(element: ElementRef<'_, S>) -> Result<(), DavXmlError> {
    if element
        .children()
        .any(|child| matches!(child, NodeRef::Text(_) | NodeRef::CData(_)))
    {
        Err(DavXmlError::InvalidGrammar)
    } else {
        Ok(())
    }
}

fn require_property_names<S: AsRef<[u8]>>(container: ElementRef<'_, S>) -> Result<(), DavXmlError> {
    require_element_content(container)?;
    for property in container.child_elements() {
        require_property_name(property)?;
    }
    Ok(())
}

fn require_property_name<S: AsRef<[u8]>>(property: ElementRef<'_, S>) -> Result<(), DavXmlError> {
    // In a property-name context every child element is unrecognized and RFC 4918 section 17
    // removes its complete subtree from semantic processing. Direct character data would still
    // be a property value, which PROPFIND/REPORT selectors and PROPPATCH remove do not permit.
    require_element_content(property)
}

fn collect_requested_properties<S: AsRef<[u8]>>(
    container: ElementRef<'_, S>,
    mut remaining: usize,
) -> Result<Vec<DavRequestedProperty>, DavXmlError> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for element in container.child_elements() {
        // A repeated name is hashed too, and a namespace name can be long, so every name counts.
        let size = element
            .name()
            .len()
            .saturating_add(element.namespace().map_or(0, str::len))
            .saturating_add(element.prefix().map_or(0, str::len));
        remaining = remaining.checked_sub(size).ok_or(DavXmlError::TooLarge)?;
        if seen.insert((element.namespace(), element.name())) {
            result.push(requested_property(element));
        }
    }
    Ok(result)
}

fn requested_property<S: AsRef<[u8]>>(element: ElementRef<'_, S>) -> DavRequestedProperty {
    DavRequestedProperty {
        name: element.name().to_owned(),
        namespace: element.namespace().map(str::to_owned),
        prefix: element.prefix().map(str::to_owned),
    }
}

fn webdav_parse_options() -> ParseOptions {
    // White space between protocol elements is formatting. Owners and property values keep
    // theirs: a fragment reads its element from the source.
    ParseOptions::new()
        .max_elements(REQUEST_XML_MAX_ELEMENTS)
        .max_depth(REQUEST_XML_MAX_DEPTH)
        .whitespace(Whitespace::Trimmed)
}

fn map_forge_xml_error(error: &XmlError) -> DavXmlError {
    match error {
        XmlError::Safety(error) => (*error).into(),
        XmlError::InvalidXml(_) | XmlError::InvalidData(_) | XmlError::Io(_) => {
            DavXmlError::Malformed
        }
    }
}
