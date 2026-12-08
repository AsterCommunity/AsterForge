//! Event-based XML validation and shared parsing limits.

use std::borrow::Cow;

use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::escape::unescape;
use quick_xml::events::{BytesStart, Event};

use crate::syntax::{
    XML_NAMESPACE_URI, check_declaration_is_first, check_namespace_binding,
    check_text_outside_root, check_unique_expanded_names, configure_reader, content_outside_root,
    invalid_name, map_quick_xml_error_at, qualified_name_parts, split_qualified_name,
    unbound_prefix,
};
use crate::{DEFAULT_XML_MAX_DEPTH, XmlError, XmlSafetyError, XmlSyntaxError, XmlSyntaxProblem};

const DEFAULT_MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_MAX_ELEMENTS: usize = 100_000;
const DEFAULT_MAX_ATTRIBUTES_PER_ELEMENT: usize = 1_024;
const DEFAULT_MAX_TEXT_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_MAX_EVENTS: usize = 1_000_000;

/// Finite resource and declaration limits applied to untrusted XML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XmlSafetyPolicy {
    /// Maximum accepted total input size in bytes.
    pub max_input_bytes: usize,
    /// Maximum element nesting depth.
    pub max_depth: usize,
    /// Maximum total number of elements in one document.
    pub max_elements: usize,
    /// Maximum number of attributes, including namespace declarations, on one element.
    pub max_attributes_per_element: usize,
    /// Maximum cumulative decoded text size in bytes per document.
    pub max_text_bytes: usize,
    /// Maximum number of parser events per document.
    pub max_events: usize,
    /// Maximum namespace declarations simultaneously in scope.
    pub max_namespace_bindings: usize,
    /// Whether a document type declaration is rejected outright.
    pub reject_doctype: bool,
}

impl XmlSafetyPolicy {
    /// A conservative policy suitable for network and storage protocol input.
    #[must_use]
    pub const fn untrusted() -> Self {
        Self {
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            max_depth: DEFAULT_XML_MAX_DEPTH,
            max_elements: DEFAULT_MAX_ELEMENTS,
            max_attributes_per_element: DEFAULT_MAX_ATTRIBUTES_PER_ELEMENT,
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
            max_events: DEFAULT_MAX_EVENTS,
            max_namespace_bindings: 128,
            reject_doctype: true,
        }
    }

    pub(crate) fn validate(self) -> Result<(), XmlSafetyError> {
        if self.max_input_bytes == 0
            || self.max_depth == 0
            || self.max_elements == 0
            || self.max_attributes_per_element == 0
            || self.max_text_bytes == 0
            || self.max_events == 0
            || self.max_namespace_bindings == 0
        {
            Err(XmlSafetyError::InvalidPolicy)
        } else {
            Ok(())
        }
    }
}

impl Default for XmlSafetyPolicy {
    fn default() -> Self {
        Self::untrusted()
    }
}

/// Tree parsing behavior. Safety limits remain finite by default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParseOptions {
    /// Finite resource and declaration limits applied while scanning.
    pub safety: XmlSafetyPolicy,
    /// Drops text that is XML white space only and trims the rest, once per run of character
    /// data: text and the entity and character references in it form one run, so the white space
    /// around a reference, as in `Tom &amp; Jerry`, is kept. CDATA sections are trimmed on their
    /// own. Use it only where white space is formatting; character data keeps it.
    pub trim_whitespace: bool,
}

impl ParseOptions {
    /// Creates the default bounded options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the safety policy wholesale.
    #[must_use]
    pub fn safety_policy(mut self, policy: XmlSafetyPolicy) -> Self {
        self.safety = policy;
        self
    }

    /// Overrides the maximum element nesting depth.
    #[must_use]
    pub fn max_depth(mut self, value: usize) -> Self {
        self.safety.max_depth = value;
        self
    }

    /// Overrides the maximum total element count.
    #[must_use]
    pub fn max_elements(mut self, value: usize) -> Self {
        self.safety.max_elements = value;
        self
    }

    /// Overrides the maximum accepted input size in bytes.
    #[must_use]
    pub fn max_size(mut self, value: usize) -> Self {
        self.safety.max_input_bytes = value;
        self
    }

    /// Overrides the maximum attribute count per element.
    #[must_use]
    pub fn max_attributes_per_element(mut self, value: usize) -> Self {
        self.safety.max_attributes_per_element = value;
        self
    }

    /// Overrides the maximum cumulative text size in bytes.
    #[must_use]
    pub fn max_text_bytes(mut self, value: usize) -> Self {
        self.safety.max_text_bytes = value;
        self
    }

    /// Overrides the maximum parser event count.
    #[must_use]
    pub fn max_events(mut self, value: usize) -> Self {
        self.safety.max_events = value;
        self
    }

    /// Controls whether document type declarations are accepted; they stay rejected by
    /// default.
    #[must_use]
    pub fn allow_dtd(mut self, allow: bool) -> Self {
        self.safety.reject_doctype = !allow;
        self
    }

    /// Controls trimming of whitespace-only text nodes.
    #[must_use]
    pub fn trim_whitespace(mut self, trim: bool) -> Self {
        self.trim_whitespace = trim;
        self
    }
}

/// Validates one complete XML document without constructing a DOM.
///
/// # Errors
///
/// Returns a safety error when `policy` is invalid or the document is malformed, exceeds a limit,
/// uses forbidden DTD/entity features, or contains invalid encoding.
pub fn validate_xml_input(bytes: &[u8], policy: XmlSafetyPolicy) -> Result<(), XmlSafetyError> {
    scan_xml(bytes, &ParseOptions::new().safety_policy(policy))
        .map(|_| ())
        .map_err(|error| safety_error(&error))
}

/// Returns the local name of a validated document root.
///
/// # Errors
///
/// Returns a safety error when `policy` is invalid, the document has no single valid root, exceeds
/// a limit, uses forbidden DTD/entity features, or contains invalid encoding.
pub fn xml_root_local_name(
    bytes: &[u8],
    policy: XmlSafetyPolicy,
) -> Result<String, XmlSafetyError> {
    scan_xml(bytes, &ParseOptions::new().safety_policy(policy))
        .map_err(|error| safety_error(&error))?
        .ok_or(XmlSafetyError::Malformed)
}

fn safety_error(error: &XmlError) -> XmlSafetyError {
    match error {
        XmlError::Safety(error) => *error,
        XmlError::InvalidXml(_) | XmlError::InvalidData(_) | XmlError::Io(_) => {
            XmlSafetyError::Malformed
        }
    }
}

#[derive(Debug)]
struct Frame {
    qualified_name: String,
    binding_start: usize,
}

#[derive(Debug)]
struct NamespaceBinding {
    prefix: String,
    uri: Option<String>,
}

#[derive(Debug, Default)]
struct ScanState {
    frames: Vec<Frame>,
    bindings: Vec<NamespaceBinding>,
    root_name: Option<String>,
    root_complete: bool,
    elements: usize,
    text_bytes: usize,
    events: usize,
}

impl ScanState {
    fn count_event(&mut self, policy: XmlSafetyPolicy) -> Result<(), XmlError> {
        self.events = self
            .events
            .checked_add(1)
            .ok_or(XmlSafetyError::TooManyEvents)?;
        if self.events > policy.max_events {
            return Err(XmlSafetyError::TooManyEvents.into());
        }
        Ok(())
    }

    fn count_element(&mut self, policy: XmlSafetyPolicy) -> Result<(), XmlError> {
        let depth = self
            .frames
            .len()
            .checked_add(1)
            .ok_or(XmlSafetyError::TooDeep)?;
        if depth > policy.max_depth {
            return Err(XmlSafetyError::TooDeep.into());
        }
        self.elements = self
            .elements
            .checked_add(1)
            .ok_or(XmlSafetyError::TooManyElements)?;
        if self.elements > policy.max_elements {
            return Err(XmlSafetyError::TooManyElements.into());
        }
        Ok(())
    }

    fn count_text(&mut self, text: &str, policy: XmlSafetyPolicy) -> Result<(), XmlError> {
        self.text_bytes = self
            .text_bytes
            .checked_add(text.len())
            .ok_or(XmlSafetyError::TextTooLarge)?;
        if self.text_bytes > policy.max_text_bytes {
            return Err(XmlSafetyError::TextTooLarge.into());
        }
        Ok(())
    }

    fn namespace(&self, prefix: &str) -> Option<&str> {
        if prefix == "xml" {
            return Some(XML_NAMESPACE_URI);
        }
        self.bindings
            .iter()
            .rev()
            .find(|binding| binding.prefix == prefix)
            .and_then(|binding| binding.uri.as_deref())
    }
}

fn scan_xml(bytes: &[u8], options: &ParseOptions) -> Result<Option<String>, XmlError> {
    options.safety.validate()?;
    if bytes.len() > options.safety.max_input_bytes {
        return Err(XmlSafetyError::InputTooLarge.into());
    }

    let mut reader = Reader::from_reader(bytes);
    configure_reader(reader.config_mut());
    let mut state = ScanState::default();

    loop {
        let event = reader.read_event().map_err(|error| {
            let error_position = usize::try_from(reader.error_position()).unwrap_or(bytes.len());
            map_quick_xml_error_at(error, error_position, bytes, options.safety.reject_doctype)
        })?;
        if !matches!(event, Event::Eof) {
            state.count_event(options.safety)?;
        }
        match event {
            Event::Start(start) => {
                state.count_element(options.safety)?;
                let frame = scan_element(&reader, &mut state, &start, options.safety)?;
                state.frames.push(frame);
            }
            Event::Empty(start) => {
                state.count_element(options.safety)?;
                let frame = scan_element(&reader, &mut state, &start, options.safety)?;
                state.bindings.truncate(frame.binding_start);
                if state.frames.is_empty() {
                    state.root_complete = true;
                }
            }
            Event::End(end) => {
                let end_name = end.name();
                let qualified_name = end_name.as_ref();
                let frame = state.frames.pop().ok_or(XmlSafetyError::Malformed)?;
                if frame.qualified_name != qualified_name {
                    return Err(XmlSafetyError::Malformed.into());
                }
                state.bindings.truncate(frame.binding_start);
                if state.frames.is_empty() {
                    state.root_complete = true;
                }
            }
            Event::Text(text) => {
                let raw = text.as_ref();
                if state.frames.is_empty() {
                    check_text_outside_root(raw)?;
                }
                let value =
                    unescape(raw).map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
                state.count_text(value.as_ref(), options.safety)?;
            }
            Event::CData(_) | Event::GeneralRef(_) if state.frames.is_empty() => {
                return Err(content_outside_root());
            }
            Event::CData(text) => state.count_text(text.as_ref(), options.safety)?,
            Event::GeneralRef(reference) => {
                let value = decode_reference(&reference)?;
                state.count_text(value.as_ref(), options.safety)?;
            }
            Event::Decl(_) => check_declaration_is_first(state.events == 1)?,
            Event::DocType(_) => {
                if options.safety.reject_doctype {
                    return Err(XmlSafetyError::ExternalEntity.into());
                }
                if state.root_name.is_some() || !state.frames.is_empty() || state.root_complete {
                    return Err(XmlSafetyError::Malformed.into());
                }
            }
            Event::Comment(_) | Event::PI(_) => {}
            Event::Eof => {
                if !state.frames.is_empty() || !state.root_complete {
                    return Err(XmlSafetyError::Malformed.into());
                }
                return Ok(state.root_name);
            }
        }
    }
}

fn scan_element(
    _reader: &Reader<&[u8]>,
    state: &mut ScanState,
    start: &BytesStart<'_>,
    policy: XmlSafetyPolicy,
) -> Result<Frame, XmlError> {
    if state.frames.is_empty() && state.root_complete {
        return Err(XmlSafetyError::Malformed.into());
    }
    let start_name = start.name();
    let qualified_name = start_name.as_ref();
    let (prefix, local_name) = qualified_name_parts(qualified_name).ok_or_else(invalid_name)?;
    let binding_start = state.bindings.len();
    let mut attribute_count = 0usize;

    for attribute in start.attributes() {
        attribute_count = attribute_count
            .checked_add(1)
            .ok_or(XmlSafetyError::TooManyAttributes)?;
        if attribute_count > policy.max_attributes_per_element {
            return Err(XmlSafetyError::TooManyAttributes.into());
        }
        let attribute = attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
        let name = attribute.key.as_ref();
        qualified_name_parts(name).ok_or_else(invalid_name)?;
        if name == "xmlns" || name.starts_with("xmlns:") {
            let namespace_prefix = name.strip_prefix("xmlns:").unwrap_or("");
            let uri = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            check_namespace_binding(namespace_prefix, &uri).map_err(|problem| {
                XmlSyntaxError::new(XmlSyntaxProblem::NamespaceBinding(problem))
            })?;
            if state.bindings.len() >= policy.max_namespace_bindings {
                return Err(XmlSafetyError::TooManyNamespaces.into());
            }
            state.bindings.push(NamespaceBinding {
                prefix: namespace_prefix.to_owned(),
                uri: (!uri.is_empty()).then(|| uri.into_owned()),
            });
        }
    }

    if let Some(prefix) = prefix
        && state.namespace(prefix).is_none()
    {
        return Err(unbound_prefix());
    }
    let mut expanded_names = Vec::new();
    for attribute in start.attributes() {
        let attribute = attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
        let name = attribute.key.0;
        if name == "xmlns" || name.starts_with("xmlns:") {
            continue;
        }
        let (prefix, local_name) = split_qualified_name(name);
        if let Some(prefix) = prefix {
            let namespace = state.namespace(prefix).ok_or_else(unbound_prefix)?;
            expanded_names.push((namespace, local_name));
        }
    }
    check_unique_expanded_names(&mut expanded_names)?;

    if state.root_name.is_none() {
        state.root_name = Some(local_name.to_owned());
    }
    Ok(Frame {
        qualified_name: qualified_name.to_owned(),
        binding_start,
    })
}

fn decode_reference<'a>(
    reference: &quick_xml::events::BytesRef<'a>,
) -> Result<Cow<'a, str>, XmlError> {
    if let Some(character) = reference
        .resolve_char_ref()
        .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?
    {
        return Ok(Cow::Owned(character.to_string()));
    }
    Ok(Cow::Borrowed(match reference.as_ref() {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "apos" => "'",
        "quot" => "\"",
        _ => return Err(XmlSafetyError::ExternalEntity.into()),
    }))
}
