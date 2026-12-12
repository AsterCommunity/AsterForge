//! Self-contained XML elements kept as text instead of a tree.

use std::sync::Arc;

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::syntax::{
    configure_reader, decode_reference, map_quick_xml_error, split_qualified_name,
};
use crate::{
    ElementRef, XmlError, XmlSafetyError, XmlSafetyPolicy, XmlStreamEvent, XmlStreamReader,
};

mod builder;

pub(crate) use builder::{FragmentBuilder, OuterBindings};

/// One validated XML element, kept as text that does not depend on the document it came from.
///
/// Use it to store a client's element and to write it back later: [`Self::as_str`] goes to the
/// database, [`Self::from_stored`] reads it again, and
/// [`XmlStreamWriter::write_fragment`](crate::XmlStreamWriter::write_fragment) puts it into a
/// response. No step builds a tree, and a clone shares the text.
///
/// Every constructor gives the same form:
///
/// - All character data is kept, white space included, also from a document parsed with
///   [`ParseOptions::whitespace`](crate::ParseOptions::whitespace). CDATA sections are
///   kept byte for byte.
/// - Comments and processing instructions are dropped.
/// - The root declares each namespace that the element uses and an ancestor declared, and
///   `xmlns=""` if an unprefixed element is in no namespace. Other bindings of the ancestors are
///   left out. The element's own declarations stay, used or not.
/// - A prefix counts as used in the name of an element or attribute, and also where `prefix:`
///   begins a word of text or of an attribute value, as in `xsi:type="xs:boolean"`.
/// - The root carries the `xml:lang` it inherits.
///
/// For the same element, the text is never longer than the source plus the declarations and the
/// `xml:lang` added to the root. Reading a fragment's own text gives the same text again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlFragment {
    xml: Arc<str>,
    /// The root's qualified name is `xml[1..=qualified_name_length]`.
    qualified_name_length: usize,
    namespace: Option<Arc<str>>,
    shape: FragmentShape,
}

/// What a writer's limits need to know about a fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct FragmentShape {
    /// Nesting depth, the root included.
    pub(crate) depth: usize,
    /// The most attributes on one element, namespace declarations included.
    pub(crate) attributes: usize,
    /// The most namespace declarations in scope at one element.
    pub(crate) namespace_bindings: usize,
}

impl XmlFragment {
    /// Takes `element` out of its document.
    ///
    /// `policy` limits the result: [`XmlSafetyPolicy::max_input_bytes`] is the longest text
    /// allowed. [`Self::from_stored`] accepts the text again under the same policy.
    ///
    /// A declaration of an ancestor is copied into every fragment that uses it. A caller that
    /// takes many elements out of one document has to lower `max_input_bytes` by what it has
    /// taken so far.
    ///
    /// # Errors
    ///
    /// Returns an error when `policy` is invalid, the result exceeds it, or a value contains a
    /// character that XML 1.0 §2.2 forbids.
    pub fn from_element<S: AsRef<[u8]>>(
        element: ElementRef<'_, S>,
        policy: XmlSafetyPolicy,
    ) -> Result<Self, XmlError> {
        policy.validate()?;
        let outer = |name: &str| element.outer_namespace(name);
        let mut builder = FragmentBuilder::new(policy, OuterBindings::InScope);
        let mut reader = Reader::from_reader(element.raw_xml());
        configure_reader(reader.config_mut());
        loop {
            match reader.read_event().map_err(map_quick_xml_error)? {
                Event::Start(start) => builder.start(&start, outer)?,
                Event::Empty(start) => {
                    builder.start(&start, outer)?;
                    builder.end(start.name().into_inner())?;
                }
                Event::End(end) => builder.end(end.name().into_inner())?,
                Event::Text(text) => builder.text(&text.xml10_content(), outer)?,
                Event::GeneralRef(reference) => {
                    builder.text(&decode_reference(&reference)?, outer)?;
                }
                Event::CData(cdata) => builder.cdata(&cdata, outer)?,
                Event::Comment(_) | Event::PI(_) => {}
                Event::Decl(_) | Event::DocType(_) => {
                    return Err(XmlSafetyError::Malformed.into());
                }
                Event::Eof => return builder.finish(|| element.inherited_language()),
            }
        }
    }

    /// Reads a stored element: one complete document, validated in one streaming pass.
    ///
    /// The result has the form every constructor gives, so a value stored by other code may come
    /// back with different bytes, such as without its comments.
    ///
    /// # Errors
    ///
    /// Returns an error when `policy` is invalid, or `xml` is malformed, exceeds `policy` or
    /// contains a character that XML 1.0 §2.2 forbids.
    pub fn from_stored(xml: &[u8], policy: XmlSafetyPolicy) -> Result<Self, XmlError> {
        let mut reader = XmlStreamReader::new(xml, policy)?;
        loop {
            match reader.read_event()? {
                XmlStreamEvent::Start(_) | XmlStreamEvent::Empty(_) => break,
                XmlStreamEvent::Eof => return Err(XmlSafetyError::Malformed.into()),
                XmlStreamEvent::End(_)
                | XmlStreamEvent::Text(_)
                | XmlStreamEvent::CData(_)
                | XmlStreamEvent::Comment(_)
                | XmlStreamEvent::ProcessingInstruction(_)
                | XmlStreamEvent::Declaration => {}
            }
        }
        let fragment = reader.capture_current(policy.max_input_bytes)?;
        while !matches!(reader.read_event()?, XmlStreamEvent::Eof) {}
        Ok(fragment)
    }

    /// Returns the element's text, a complete document without an XML declaration.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.xml
    }

    /// Returns the root's local name.
    #[must_use]
    pub fn name(&self) -> &str {
        split_qualified_name(self.qualified_name()).1
    }

    /// Returns the root's namespace prefix, if it has one.
    #[must_use]
    pub fn prefix(&self) -> Option<&str> {
        split_qualified_name(self.qualified_name()).0
    }

    /// Returns the root's namespace name, or `None` when the root is in no namespace.
    #[must_use]
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    pub(crate) const fn shape(&self) -> FragmentShape {
        self.shape
    }

    fn qualified_name(&self) -> &str {
        self.xml.get(1..=self.qualified_name_length).unwrap_or("")
    }
}
