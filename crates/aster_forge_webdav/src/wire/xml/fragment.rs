//! Client XML that a product stores: LOCK owners and dead property values.

use aster_forge_xml::{ElementRef, XmlFragment, XmlSafetyPolicy, is_xml_char};

use super::{DavXmlElement, DavXmlError, map_forge_xml_error};
use crate::{
    ports::backend::DavProp,
    wire::xml::DavRequestedProperty,
    wire::xml::response::{dav_property_name_element, dav_property_text_element},
};

/// One element a client sent, validated and kept as text: a LOCK owner or a dead property value.
///
/// It is complete on its own, with every namespace it uses declared and the `xml:lang` it
/// inherited on its root. A product stores [`Self::as_str`] and reads it again with
/// [`Self::from_stored`]; responses contain the same text. No tree is built at any point, and a
/// clone shares the text.
///
/// RFC 4918 §4.3: every character of a property value is kept, white space included. Comments and
/// processing instructions are dropped, which §4.3 allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavXmlFragment(XmlFragment);

impl DavXmlFragment {
    /// Reads a stored element in one streaming pass. A leading XML declaration is left out.
    ///
    /// The limits are those of [`XmlSafetyPolicy::untrusted`], which are wider than those of a
    /// request body, so that elements stored under earlier limits stay readable.
    ///
    /// # Errors
    ///
    /// Returns [`DavXmlError`] when `xml` is not one well-formed element or exceeds the limits.
    pub fn from_stored(xml: &[u8]) -> Result<Self, DavXmlError> {
        XmlFragment::from_stored(xml, XmlSafetyPolicy::untrusted())
            .map(Self)
            .map_err(|error| map_forge_xml_error(&error))
    }

    /// Takes `element` out of a request and its length out of `remaining_bytes`. A namespace or
    /// `xml:lang` of the request is copied into every element that inherits it, so the sum over
    /// one request needs its own limit.
    pub(super) fn from_request<S: AsRef<[u8]>>(
        element: ElementRef<'_, S>,
        remaining_bytes: &mut usize,
    ) -> Result<Self, DavXmlError> {
        if *remaining_bytes == 0 {
            return Err(DavXmlError::TooLarge);
        }
        let policy = XmlSafetyPolicy {
            max_input_bytes: *remaining_bytes,
            ..XmlSafetyPolicy::untrusted()
        };
        let fragment = XmlFragment::from_element(element, policy)
            .map_err(|error| map_forge_xml_error(&error))?;
        *remaining_bytes = remaining_bytes.saturating_sub(fragment.as_str().len());
        Ok(Self(fragment))
    }

    /// Returns the element's text, which is what a product stores.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns the root's local name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.0.name()
    }

    /// Returns the root's namespace prefix, if it has one.
    #[must_use]
    pub fn prefix(&self) -> Option<&str> {
        self.0.prefix()
    }

    /// Returns the root's namespace name, or `None` when the root is in no namespace.
    #[must_use]
    pub fn namespace(&self) -> Option<&str> {
        self.0.namespace()
    }

    /// Wraps a value composed for one response, which can be larger than a stored one.
    pub(crate) const fn composed(fragment: XmlFragment) -> Self {
        Self(fragment)
    }

    pub(crate) const fn xml(&self) -> &XmlFragment {
        &self.0
    }
}

/// The name of a stored property. An empty namespace name means no namespace.
impl From<&DavProp> for DavRequestedProperty {
    fn from(property: &DavProp) -> Self {
        Self {
            name: property.name.clone(),
            namespace: property
                .namespace
                .clone()
                .filter(|namespace| !namespace.is_empty()),
            prefix: property.prefix.clone(),
        }
    }
}

/// One property in a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavPropertyElement {
    /// XML that the server composed.
    Element(DavXmlElement),
    /// A client's XML, written as it was stored, with its own prefixes.
    Fragment(DavXmlFragment),
}

impl DavPropertyElement {
    /// Returns a stored dead property as it appears in a response.
    ///
    /// A value is either XML or text. XML is one element with the property's own name, as
    /// PROPPATCH stores it. Anything else is text, such as a value a product stored through
    /// another API, and is written escaped below the property's name. A character that XML cannot
    /// express (XML 1.0 §2.2) becomes U+FFFD. Without a value the property is empty.
    #[must_use]
    pub fn from_stored(property: &DavProp) -> Self {
        let name = DavRequestedProperty::from(property);
        let Some(value) = property.xml.as_deref().filter(|value| !value.is_empty()) else {
            return dav_property_name_element(&name).into();
        };
        match DavXmlFragment::from_stored(value) {
            Ok(fragment)
                if fragment.name() == name.name
                    && fragment.namespace() == name.namespace.as_deref() =>
            {
                fragment.into()
            }
            _ => {
                let text = String::from_utf8_lossy(value)
                    .chars()
                    .map(|character| {
                        if is_xml_char(character) {
                            character
                        } else {
                            char::REPLACEMENT_CHARACTER
                        }
                    })
                    .collect::<String>();
                dav_property_text_element(&name, text).into()
            }
        }
    }

    /// Returns the property's local name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Element(element) => &element.name,
            Self::Fragment(fragment) => fragment.name(),
        }
    }

    /// Returns the property's namespace name, or `None` when it is in no namespace.
    #[must_use]
    pub fn namespace(&self) -> Option<&str> {
        match self {
            Self::Element(element) => element.namespace.as_deref(),
            Self::Fragment(fragment) => fragment.namespace(),
        }
    }

    /// Returns the length of the names, values and text it contains.
    pub(crate) fn content_bytes(&self) -> usize {
        match self {
            Self::Element(element) => element.content_bytes(),
            Self::Fragment(fragment) => fragment.as_str().len(),
        }
    }
}

impl From<DavXmlElement> for DavPropertyElement {
    fn from(element: DavXmlElement) -> Self {
        Self::Element(element)
    }
}

impl From<DavXmlFragment> for DavPropertyElement {
    fn from(fragment: DavXmlFragment) -> Self {
        Self::Fragment(fragment)
    }
}
