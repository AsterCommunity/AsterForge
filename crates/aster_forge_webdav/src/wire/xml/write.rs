//! Serialization of the XML that the server composes.

use std::collections::BTreeMap;
use std::io::Write;

use aster_forge_xml::{
    DEFAULT_XML_MAX_DEPTH, XML_NAMESPACE_URI, XmlError, XmlSafetyPolicy, XmlStreamWriter,
    XmlWriteAttribute, XmlWriteOptions,
};

use super::{DavXmlElement, DavXmlNode};
use crate::wire::xml::DavPropertyElement;

/// Why the server could not write XML it composed: the XML writer refused it, or the composed model
/// breaks a rule of the `WebDAV` elements it builds. The last three are this crate's own, so the
/// generic XML error type carries no `WebDAV` meaning.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DavComposeError {
    /// The XML writer refused the output.
    #[error(transparent)]
    Xml(#[from] XmlError),
    /// One element binds a prefix to two namespaces.
    #[error("an element binds one prefix to two namespaces")]
    ConflictingNamespaceBinding,
    /// One element binds the default namespace twice.
    #[error("an element binds the default namespace twice")]
    ConflictingDefaultNamespace,
    /// A `DAV:status` code is not an HTTP status
    /// ([RFC 4918 §14.28](https://www.rfc-editor.org/rfc/rfc4918#section-14.28)).
    #[error("a status code is not an HTTP status")]
    InvalidStatusCode,
}

impl DavComposeError {
    /// The XML writer's error, when it was the writer that refused the output.
    pub(crate) const fn xml(&self) -> Option<&XmlError> {
        match self {
            Self::Xml(error) => Some(error),
            Self::ConflictingNamespaceBinding
            | Self::ConflictingDefaultNamespace
            | Self::InvalidStatusCode => None,
        }
    }
}

/// Limits of a response: any [`DavXmlFragment`](crate::wire::xml::DavXmlFragment) fits below the elements
/// that the server puts around it, so one stored value cannot make a response fail.
pub(crate) const fn response_write_options() -> XmlWriteOptions {
    let stored = XmlSafetyPolicy::untrusted();
    // Small constants on both sides, so neither operation saturates.
    XmlWriteOptions::new()
        .max_depth(DEFAULT_XML_MAX_DEPTH.saturating_add(stored.max_depth))
        .max_attributes_per_element(stored.max_attributes_per_element)
        .max_namespace_bindings(stored.max_namespace_bindings.saturating_mul(2))
}

/// The namespace bindings in scope while a tree is written.
///
/// There is one table for the whole tree. An element records what it replaces and puts it back
/// when it ends, so the cost does not grow with the depth.
#[derive(Debug, Default)]
pub(crate) struct NamespaceScope {
    bindings: BTreeMap<String, String>,
    replaced: Vec<(String, Option<String>)>,
}

impl NamespaceScope {
    /// A scope in which `D` is bound to `DAV:`.
    pub(crate) fn dav() -> Self {
        Self {
            bindings: BTreeMap::from([("D".to_owned(), "DAV:".to_owned())]),
            replaced: Vec::new(),
        }
    }

    fn get(&self, prefix: &str) -> Option<&str> {
        if prefix == "xml" {
            return Some(XML_NAMESPACE_URI);
        }
        self.bindings.get(prefix).map(String::as_str)
    }

    fn bind(&mut self, prefix: &str, namespace: &str) {
        if self.get(prefix) != Some(namespace) {
            let previous = self
                .bindings
                .insert(prefix.to_owned(), namespace.to_owned());
            self.replaced.push((prefix.to_owned(), previous));
        }
    }

    /// Puts back every binding replaced since `replaced` had the length `mark`.
    fn restore(&mut self, mark: usize) {
        while self.replaced.len() > mark {
            match self.replaced.pop() {
                Some((prefix, Some(namespace))) => {
                    self.bindings.insert(prefix, namespace);
                }
                Some((prefix, None)) => {
                    self.bindings.remove(&prefix);
                }
                None => {}
            }
        }
    }
}

pub(crate) fn write_property<W: Write>(
    writer: &mut XmlStreamWriter<W>,
    property: &DavPropertyElement,
    scope: &mut NamespaceScope,
) -> Result<(), DavComposeError> {
    match property {
        DavPropertyElement::Element(element) => write_element(writer, element, scope),
        DavPropertyElement::Fragment(fragment) => Ok(writer.write_fragment(fragment.xml())?),
    }
}

pub(crate) fn write_element<W: Write>(
    writer: &mut XmlStreamWriter<W>,
    element: &DavXmlElement,
    scope: &mut NamespaceScope,
) -> Result<(), DavComposeError> {
    let mark = scope.replaced.len();
    let result = write_element_in_scope(writer, element, scope);
    scope.restore(mark);
    result
}

fn write_element_in_scope<W: Write>(
    writer: &mut XmlStreamWriter<W>,
    element: &DavXmlElement,
    scope: &mut NamespaceScope,
) -> Result<(), DavComposeError> {
    let qualified_name = element.prefix.as_ref().map_or_else(
        || element.name.clone(),
        |prefix| format!("{prefix}:{}", element.name),
    );
    let mut attributes = BTreeMap::new();
    for (prefix, namespace) in &element.namespaces {
        if scope.get(prefix) != Some(namespace.as_str()) {
            attributes.insert(declaration_name(prefix), namespace.as_str());
            scope.bind(prefix, namespace);
        }
    }
    for (name, value) in &element.attributes {
        attributes.insert(name.clone(), value);
        if let Some(prefix) = namespace_declaration_prefix(name) {
            scope.bind(prefix, value);
        }
    }

    if let Some(namespace) = &element.namespace {
        let prefix = element.prefix.as_deref().unwrap_or("");
        if scope.get(prefix) != Some(namespace.as_str()) {
            if attributes
                .insert(declaration_name(prefix), namespace)
                .is_some()
            {
                return Err(DavComposeError::ConflictingNamespaceBinding);
            }
            scope.bind(prefix, namespace);
        }
    } else if element.prefix.is_none() && scope.get("").is_some_and(|uri| !uri.is_empty()) {
        if attributes.insert(declaration_name(""), "").is_some() {
            return Err(DavComposeError::ConflictingDefaultNamespace);
        }
        scope.bind("", "");
    }

    let write_attributes = attributes
        .iter()
        .map(|(name, value)| XmlWriteAttribute::new(name, value));
    if element.children.is_empty() {
        return Ok(writer.empty_element(&qualified_name, write_attributes)?);
    }
    writer.start_element(&qualified_name, write_attributes)?;
    for child in &element.children {
        match child {
            DavXmlNode::Element(element) => write_element(writer, element, scope)?,
            DavXmlNode::Text(text) => writer.text(text)?,
            DavXmlNode::Fragment(fragment) => writer.write_fragment(fragment.xml())?,
        }
    }
    Ok(writer.end_element()?)
}

fn declaration_name(prefix: &str) -> String {
    if prefix.is_empty() {
        "xmlns".to_owned()
    } else {
        format!("xmlns:{prefix}")
    }
}

fn namespace_declaration_prefix(name: &str) -> Option<&str> {
    if name == "xmlns" {
        Some("")
    } else {
        name.strip_prefix("xmlns:")
    }
}
