//! Bounded, namespace-aware streaming XML reader.

use std::borrow::Cow;
use std::io::{BufRead, Take};

use aster_forge_utils::numbers::usize_to_u64;
use quick_xml::XmlVersion;
use quick_xml::events::attributes::{Attribute, Attributes as QuickAttributes};
use quick_xml::events::{BytesCData, BytesEnd, BytesPI, BytesStart, Event};
use quick_xml::reader::Reader;

mod namespaces;

use self::namespaces::StreamNamespaces;
use crate::fragment::FragmentBuilder;
use crate::namespaces::{NamespaceTable, UnboundPrefix};
use crate::syntax::{
    check_character_data, check_declaration_is_first, check_text_outside_root, configure_reader,
    content_outside_root, decode_reference, map_quick_xml_error, unbound_prefix,
};
use crate::{
    XmlDataProblem, XmlError, XmlFragment, XmlSafetyError, XmlSafetyPolicy, XmlSyntaxError,
    XmlSyntaxProblem,
};

/// A namespace-resolved XML name borrowed from one streaming event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamName<'a> {
    qualified: &'a str,
    local: &'a str,
    namespace: Option<&'a str>,
}

impl<'a> StreamName<'a> {
    /// Returns the qualified name exactly as written, including any prefix.
    #[must_use]
    pub fn qualified(self) -> &'a str {
        self.qualified
    }

    /// Returns the local name without any namespace prefix.
    #[must_use]
    pub fn local(self) -> &'a str {
        self.local
    }

    /// Returns the resolved namespace name, or `None` when the name is unprefixed and no
    /// default namespace applies.
    ///
    /// This is the declaration's normalized attribute value (Namespaces in XML 1.0 §2.3), the
    /// value the documents return: `xmlns:D="DA&#x56;:"` gives `DAV:`.
    #[must_use]
    pub fn namespace(self) -> Option<&'a str> {
        self.namespace
    }

    /// Reports whether the local name and namespace both match the given values.
    #[must_use]
    pub fn matches(self, local: &str, namespace: Option<&str>) -> bool {
        self.local == local && self.namespace == namespace
    }
}

/// A start or empty element event.
pub struct StreamStart<'a> {
    raw: BytesStart<'a>,
    namespace: Option<&'a str>,
    namespaces: &'a NamespaceTable,
    cached_attribute_values: &'a [CachedAttributeValue],
}

impl StreamStart<'_> {
    /// Resolves the start element's qualified, local, and namespace names.
    ///
    #[must_use]
    pub fn name(&self) -> StreamName<'_> {
        let qualified = self.raw.name().into_inner();
        let local = self.raw.local_name().into_inner();
        StreamName {
            qualified,
            local,
            namespace: self.namespace,
        }
    }

    /// Returns an iterator over the element's written attributes in source order.
    #[must_use]
    pub fn attributes(&self) -> StreamAttributes<'_> {
        StreamAttributes {
            inner: self.raw.attributes(),
            namespaces: self.namespaces,
            cached_values: self.cached_attribute_values,
            cached_index: 0,
            index: 0,
        }
    }

    /// Returns a matching attribute by qualified name.
    ///
    /// # Errors
    ///
    /// Returns an error when an attribute is malformed or its name, namespace, or value cannot be
    /// decoded.
    pub fn attribute(&self, qualified_name: &str) -> Result<Option<Cow<'_, str>>, XmlError> {
        for attribute in self.attributes() {
            let attribute = attribute?;
            if attribute.name()?.qualified() == qualified_name {
                return attribute.into_value().map(Some);
            }
        }
        Ok(None)
    }

    /// Returns a matching attribute by local name and namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when an attribute is malformed or its name, namespace, or value cannot be
    /// decoded.
    pub fn attribute_ns(
        &self,
        local: &str,
        namespace: Option<&str>,
    ) -> Result<Option<Cow<'_, str>>, XmlError> {
        for attribute in self.attributes() {
            let attribute = attribute?;
            if attribute.name()?.matches(local, namespace) {
                return attribute.into_value().map(Some);
            }
        }
        Ok(None)
    }
}

/// Iterator over attributes of a streaming start event.
pub struct StreamAttributes<'a> {
    inner: QuickAttributes<'a>,
    namespaces: &'a NamespaceTable,
    cached_values: &'a [CachedAttributeValue],
    cached_index: usize,
    index: usize,
}

impl<'a> Iterator for StreamAttributes<'a> {
    type Item = Result<StreamAttribute<'a>, XmlError>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.index;
        self.index = self.index.saturating_add(1);
        let cached_value = self
            .cached_values
            .get(self.cached_index)
            .and_then(|cached| {
                if cached.index == index {
                    // At most one step per cached value, so this never saturates.
                    self.cached_index = self.cached_index.saturating_add(1);
                    Some(cached.value.as_str())
                } else {
                    None
                }
            });
        self.inner.next().map(|attribute| {
            attribute
                .map(|raw| StreamAttribute {
                    raw,
                    namespaces: self.namespaces,
                    cached_value,
                })
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))
        })
    }
}

/// A namespace-resolved attribute borrowed from a streaming start event.
pub struct StreamAttribute<'a> {
    raw: Attribute<'a>,
    namespaces: &'a NamespaceTable,
    cached_value: Option<&'a str>,
}

impl<'a> StreamAttribute<'a> {
    /// Resolves the attribute's qualified, local, and namespace names.
    ///
    /// # Errors
    ///
    /// Returns an error when its namespace cannot be resolved.
    pub fn name(&self) -> Result<StreamName<'_>, XmlError> {
        let qualified = self.raw.key.into_inner();
        let local = self.raw.key.local_name().into_inner();
        let namespace = self
            .namespaces
            .attribute_namespace(qualified)
            .map_err(|UnboundPrefix| unbound_prefix())?;
        Ok(StreamName {
            qualified,
            local,
            namespace,
        })
    }

    /// Decodes and normalizes the attribute value without consuming the event.
    ///
    /// # Errors
    ///
    /// Returns an error when the attribute value has invalid entity syntax.
    pub fn value(&self) -> Result<Cow<'_, str>, XmlError> {
        if let Some(value) = self.cached_value {
            return Ok(Cow::Borrowed(value));
        }
        self.raw
            .normalized_value(XmlVersion::Explicit1_0)
            .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))
    }

    /// Decodes and normalizes the attribute value while consuming the event.
    ///
    /// # Errors
    ///
    /// Returns an error when the attribute value has invalid entity syntax.
    pub fn into_value(self) -> Result<Cow<'a, str>, XmlError> {
        if let Some(value) = self.cached_value {
            return Ok(Cow::Borrowed(value));
        }
        self.raw
            .normalized_value(XmlVersion::Explicit1_0)
            .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))
    }
}

/// An end element event.
#[derive(Debug)]
pub struct StreamEnd<'a> {
    raw: BytesEnd<'a>,
    namespace: Option<&'a str>,
}

impl StreamEnd<'_> {
    /// Resolves the end element's qualified, local, and namespace names.
    ///
    #[must_use]
    pub fn name(&self) -> StreamName<'_> {
        let qualified = self.raw.name().into_inner();
        let local = self.raw.local_name().into_inner();
        StreamName {
            qualified,
            local,
            namespace: self.namespace,
        }
    }
}

/// Decoded and unescaped character data.
pub struct StreamText<'a> {
    value: Cow<'a, str>,
    namespaces: &'a NamespaceTable,
}

impl StreamText<'_> {
    /// Returns the decoded, unescaped text content with line ends normalized (XML 1.0 §2.11).
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

/// Decoded CDATA content.
pub struct StreamCData<'a> {
    raw: BytesCData<'a>,
    value: Cow<'a, str>,
    namespaces: &'a NamespaceTable,
}

impl StreamCData<'_> {
    /// Returns the CDATA content with line ends normalized (XML 1.0 §2.11).
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

/// Decoded XML comment content.
pub struct StreamComment<'a> {
    value: Cow<'a, str>,
}

impl StreamComment<'_> {
    /// Returns the comment content verbatim.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

/// A processing instruction.
pub struct StreamProcessingInstruction<'a> {
    raw: BytesPI<'a>,
}

impl StreamProcessingInstruction<'_> {
    /// Returns the processing-instruction target.
    ///
    #[must_use]
    pub fn target(&self) -> &str {
        self.raw.target()
    }

    /// Returns trimmed processing-instruction content when present.
    ///
    #[must_use]
    pub fn content(&self) -> Option<&str> {
        let content = self
            .raw
            .content()
            .trim_start_matches(|character: char| character.is_ascii_whitespace());
        (!content.is_empty()).then_some(content)
    }
}

/// One bounded streaming XML event.
pub enum XmlStreamEvent<'a> {
    /// A container element opening tag.
    Start(StreamStart<'a>),
    /// A self-closing element tag.
    Empty(StreamStart<'a>),
    /// A closing element tag.
    End(StreamEnd<'a>),
    /// Decoded character data.
    Text(StreamText<'a>),
    /// Literal CDATA content.
    CData(StreamCData<'a>),
    /// A comment's verbatim content.
    Comment(StreamComment<'a>),
    /// A processing instruction.
    ProcessingInstruction(StreamProcessingInstruction<'a>),
    /// The XML declaration.
    Declaration,
    /// The end of the input.
    Eof,
}

/// What kind of element the most recently read event opened.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CurrentElement {
    Start,
    Empty,
}

struct StreamState {
    policy: XmlSafetyPolicy,
    max_input_bytes_u64: u64,
    /// How many bytes the reader can take from the input: one more than is allowed.
    read_limit: u64,
    depth: usize,
    elements: usize,
    text_bytes: usize,
    events: usize,
    root_seen: bool,
    root_complete: bool,
    current_element: Option<CurrentElement>,
    finished: bool,
}

/// A streaming XML reader that enforces [`XmlSafetyPolicy`] without retaining a full document.
pub struct XmlStreamReader<R: BufRead> {
    reader: Reader<Take<R>>,
    namespaces: StreamNamespaces,
    buffer: Vec<u8>,
    cached_attribute_values: Vec<CachedAttributeValue>,
    state: StreamState,
}

struct CachedAttributeValue {
    index: usize,
    value: String,
}

impl<R: BufRead> XmlStreamReader<R> {
    /// Creates a bounded streaming reader.
    ///
    /// # Errors
    ///
    /// Returns an error when `policy` contains a zero limit.
    pub fn new(reader: R, policy: XmlSafetyPolicy) -> Result<Self, XmlError> {
        policy.validate()?;
        let read_limit = policy.max_input_bytes.saturating_add(1);
        let read_limit = usize_to_u64(read_limit, "XML stream byte limit").unwrap_or(u64::MAX);
        let max_input_bytes_u64 =
            usize_to_u64(policy.max_input_bytes, "XML stream byte limit").unwrap_or(u64::MAX);
        let mut reader = Reader::from_reader(reader.take(read_limit));
        configure_reader(reader.config_mut());
        Ok(Self {
            reader,
            namespaces: StreamNamespaces::new(policy.max_namespace_bindings),
            buffer: Vec::new(),
            cached_attribute_values: Vec::new(),
            state: StreamState {
                policy,
                max_input_bytes_u64,
                read_limit,
                depth: 0,
                elements: 0,
                text_bytes: 0,
                events: 0,
                root_seen: false,
                root_complete: false,
                current_element: None,
                finished: false,
            },
        })
    }

    /// Returns how many bytes of the input the events read so far take: where the last event ends
    /// and the next one starts. A byte order mark counts with the first event.
    #[must_use]
    pub fn position(&self) -> u64 {
        consumed_bytes(&self.reader, &self.state)
    }

    /// Reads and validates the next XML event.
    ///
    /// # Errors
    ///
    /// Returns an error for underlying I/O failures, malformed or invalidly encoded XML, forbidden
    /// document constructs, or any configured safety-limit violation.
    pub fn read_event(&mut self) -> Result<XmlStreamEvent<'_>, XmlError> {
        if self.state.finished {
            return Ok(XmlStreamEvent::Eof);
        }
        self.state.current_element = None;
        self.namespaces.close_pending();
        self.buffer.clear();
        self.cached_attribute_values.clear();
        let event = self
            .reader
            .read_event_into(&mut self.buffer)
            .map_err(map_quick_xml_error)?;
        check_stream_position(&self.reader, &self.state)?;
        count_event(&mut self.state, &event)?;

        match event {
            Event::Start(start) => begin_element(
                &mut self.state,
                &mut self.namespaces,
                start,
                false,
                &mut self.cached_attribute_values,
            )
            .map(XmlStreamEvent::Start),
            Event::Empty(start) => begin_element(
                &mut self.state,
                &mut self.namespaces,
                start,
                true,
                &mut self.cached_attribute_values,
            )
            .map(XmlStreamEvent::Empty),
            Event::End(end) => {
                if self.state.depth == 0 {
                    return Err(XmlSafetyError::Malformed.into());
                }
                // The end tag is resolved in its element's scope, which closes with the next
                // event.
                self.namespaces.close_after_event();
                let namespace = self
                    .namespaces
                    .table()
                    .element_namespace(end.name().into_inner())
                    .map_err(|UnboundPrefix| unbound_prefix())?;
                end_element(&mut self.state);
                Ok(XmlStreamEvent::End(StreamEnd {
                    raw: end,
                    namespace,
                }))
            }
            Event::Text(text) => {
                if self.state.depth == 0 {
                    check_text_outside_root(text.as_ref())?;
                }
                check_character_data(&text)?;
                let value = text.xml10_content();
                text_event(&mut self.state, value, self.namespaces.table())
            }
            Event::CData(_) | Event::GeneralRef(_) if self.state.depth == 0 => {
                Err(content_outside_root())
            }
            Event::CData(cdata) => {
                let value = cdata.xml10_content();
                count_text(&mut self.state, &value)?;
                Ok(XmlStreamEvent::CData(StreamCData {
                    raw: cdata,
                    value,
                    namespaces: self.namespaces.table(),
                }))
            }
            Event::Comment(comment) => {
                let value = Cow::Owned(comment.as_ref().to_owned());
                Ok(XmlStreamEvent::Comment(StreamComment { value }))
            }
            Event::PI(pi) => Ok(XmlStreamEvent::ProcessingInstruction(
                StreamProcessingInstruction { raw: pi },
            )),
            Event::GeneralRef(reference) => {
                let value = decode_reference(&reference)?;
                text_event(&mut self.state, value, self.namespaces.table())
            }
            Event::Decl(_) => {
                check_declaration_is_first(self.state.events == 1)?;
                Ok(XmlStreamEvent::Declaration)
            }
            // Every document type declaration is refused ([`XmlSafetyError::ExternalEntity`]).
            Event::DocType(_) => Err(XmlSafetyError::ExternalEntity.into()),
            Event::Eof => {
                if self.state.depth != 0 || !self.state.root_complete {
                    return Err(XmlSafetyError::Malformed.into());
                }
                self.state.finished = true;
                Ok(XmlStreamEvent::Eof)
            }
        }
    }

    /// Reads direct text and CDATA until the end of the current start element.
    ///
    /// # Errors
    ///
    /// Returns an error when no current start element is available, a nested element is found, or
    /// event reading or XML validation fails.
    pub fn read_text_current(&mut self) -> Result<String, XmlError> {
        self.require_current_start()?;
        let mut output = String::new();
        loop {
            match self.read_event()? {
                XmlStreamEvent::Text(text) => output.push_str(text.value()),
                XmlStreamEvent::CData(cdata) => output.push_str(cdata.value()),
                XmlStreamEvent::Comment(_) | XmlStreamEvent::ProcessingInstruction(_) => {}
                XmlStreamEvent::End(_) => return Ok(output),
                XmlStreamEvent::Start(_) | XmlStreamEvent::Empty(_) => {
                    return Err(XmlSyntaxError::new(XmlSyntaxProblem::NestedElement).into());
                }
                XmlStreamEvent::Declaration | XmlStreamEvent::Eof => {
                    return Err(XmlSafetyError::Malformed.into());
                }
            }
        }
    }

    /// Skips the current start element and all descendants with constant retained memory.
    ///
    /// # Errors
    ///
    /// Returns an error when no current start element is available, nesting overflows, the document
    /// ends early, or event reading or XML validation fails.
    pub fn skip_current(&mut self) -> Result<(), XmlError> {
        self.require_current_start()?;
        let mut nested = 1usize;
        while nested > 0 {
            match self.read_event()? {
                XmlStreamEvent::Start(_) => {
                    nested = nested.checked_add(1).ok_or(XmlSafetyError::TooDeep)?;
                }
                // `nested` is positive inside the loop, so this never saturates.
                XmlStreamEvent::End(_) => nested = nested.saturating_sub(1),
                XmlStreamEvent::Eof => return Err(XmlSafetyError::Malformed.into()),
                XmlStreamEvent::Empty(_)
                | XmlStreamEvent::Text(_)
                | XmlStreamEvent::CData(_)
                | XmlStreamEvent::Comment(_)
                | XmlStreamEvent::ProcessingInstruction(_)
                | XmlStreamEvent::Declaration => {}
            }
        }
        Ok(())
    }

    /// Takes the current element, a start tag with its content or an empty element, out of the
    /// stream. Only its text is kept. [`XmlFragment`] describes the form.
    ///
    /// A declaration or `xml:lang` outside the element is copied into every fragment that uses it.
    /// A caller that takes many elements out of one stream has to lower `max_bytes` by what it has
    /// taken so far.
    ///
    /// # Errors
    ///
    /// Returns an error when the most recently read event is not a start tag or an empty element,
    /// `max_bytes` is zero, the element does not fit into `max_bytes`, the fragment exceeds the
    /// reader's policy, or event reading or XML validation fails.
    pub fn capture_current(&mut self, max_bytes: usize) -> Result<XmlFragment, XmlError> {
        let current = self
            .state
            .current_element
            .take()
            .ok_or(XmlDataProblem::NotAtStart)?;
        if max_bytes == 0 {
            return Err(XmlSafetyError::InvalidPolicy.into());
        }
        let policy = XmlSafetyPolicy {
            max_input_bytes: max_bytes,
            ..self.state.policy
        };
        let mut builder = FragmentBuilder::new(policy, self.namespaces.has_outer_bindings());
        let mut event_reader = Reader::from_reader(self.buffer.as_slice());
        let (Event::Start(start) | Event::Empty(start)) =
            event_reader.read_event().map_err(map_quick_xml_error)?
        else {
            return Err(XmlDataProblem::IncompleteStartBuffer.into());
        };
        builder.start(&start, outer(self.namespaces.table()))?;
        if current == CurrentElement::Empty {
            builder.end(start.name().into_inner())?;
        }
        let language = self.namespaces.language().map(str::to_owned);
        while builder.depth() > 0 {
            match self.read_event()? {
                XmlStreamEvent::Start(start) => {
                    builder.start(&start.raw, outer(start.namespaces))?;
                }
                XmlStreamEvent::Empty(start) => {
                    builder.start(&start.raw, outer(start.namespaces))?;
                    builder.end(start.raw.name().into_inner())?;
                }
                XmlStreamEvent::End(end) => builder.end(end.raw.name().into_inner())?,
                XmlStreamEvent::Text(text) => {
                    builder.text(text.value(), outer(text.namespaces))?;
                }
                XmlStreamEvent::CData(cdata) => {
                    builder.cdata(&cdata.raw, outer(cdata.namespaces))?;
                }
                XmlStreamEvent::Comment(_) | XmlStreamEvent::ProcessingInstruction(_) => {}
                XmlStreamEvent::Declaration | XmlStreamEvent::Eof => {
                    return Err(XmlSafetyError::Malformed.into());
                }
            }
        }
        builder.finish(|| language.as_deref())
    }

    /// Consumes the reader and returns the underlying bounded input.
    pub fn into_inner(self) -> R {
        self.reader.into_inner().into_inner()
    }

    fn require_current_start(&self) -> Result<(), XmlError> {
        if self.state.current_element == Some(CurrentElement::Start) {
            Ok(())
        } else {
            Err(XmlDataProblem::NotAtStart.into())
        }
    }
}

/// Resolves names for a [`FragmentBuilder`].
fn outer<'n>(namespaces: &'n NamespaceTable) -> impl Fn(&str) -> Option<&'n str> {
    move |name: &str| namespaces.element_namespace(name).ok().flatten()
}

/// quick-xml's own position leaves out a byte order mark.
fn consumed_bytes<R: BufRead>(reader: &Reader<Take<R>>, state: &StreamState) -> u64 {
    state.read_limit.saturating_sub(reader.get_ref().limit())
}

fn check_stream_position<R: BufRead>(
    reader: &Reader<Take<R>>,
    state: &StreamState,
) -> Result<(), XmlError> {
    if consumed_bytes(reader, state) > state.max_input_bytes_u64 {
        Err(XmlSafetyError::InputTooLarge.into())
    } else {
        Ok(())
    }
}

fn count_event(state: &mut StreamState, event: &Event<'_>) -> Result<(), XmlError> {
    if matches!(event, Event::Eof) {
        return Ok(());
    }
    if state.events >= state.policy.max_events {
        return Err(XmlSafetyError::TooManyEvents.into());
    }
    // Below the limit (checked above), so this never saturates; likewise the depth and the
    // element count in `begin_element`.
    state.events = state.events.saturating_add(1);
    Ok(())
}

fn begin_element<'a>(
    state: &mut StreamState,
    namespaces: &'a mut StreamNamespaces,
    start: BytesStart<'a>,
    empty: bool,
    cached_attribute_values: &'a mut Vec<CachedAttributeValue>,
) -> Result<StreamStart<'a>, XmlError> {
    if state.depth == 0 && state.root_complete {
        return Err(XmlSafetyError::Malformed.into());
    }
    if state.depth >= state.policy.max_depth {
        return Err(XmlSafetyError::TooDeep.into());
    }
    let depth = state.depth.saturating_add(1);
    if state.elements >= state.policy.max_elements {
        return Err(XmlSafetyError::TooManyElements.into());
    }
    state.elements = state.elements.saturating_add(1);
    namespaces.open_element(&start, state.policy.max_attributes_per_element)?;
    if empty {
        namespaces.close_after_event();
    }
    let namespaces = &*namespaces;
    let namespace = namespaces.check_element(&start, cached_attribute_values)?;

    state.root_seen = true;
    if empty {
        state.current_element = Some(CurrentElement::Empty);
        if state.depth == 0 {
            state.root_complete = true;
        }
    } else {
        state.depth = depth;
        state.current_element = Some(CurrentElement::Start);
    }
    Ok(StreamStart {
        raw: start,
        namespace,
        namespaces: namespaces.table(),
        cached_attribute_values,
    })
}

fn end_element(state: &mut StreamState) {
    // An end tag closes an open element (the reader checks end names), so the depth is positive
    // and this never saturates.
    state.depth = state.depth.saturating_sub(1);
    if state.depth == 0 {
        state.root_complete = true;
    }
}

fn text_event<'a>(
    state: &mut StreamState,
    value: Cow<'a, str>,
    namespaces: &'a NamespaceTable,
) -> Result<XmlStreamEvent<'a>, XmlError> {
    count_text(state, &value)?;
    Ok(XmlStreamEvent::Text(StreamText { value, namespaces }))
}

fn count_text(state: &mut StreamState, value: &str) -> Result<(), XmlError> {
    // `text_bytes` never exceeds the limit (checked below before it grows), so neither operation
    // saturates.
    let remaining = state.policy.max_text_bytes.saturating_sub(state.text_bytes);
    if value.len() > remaining {
        return Err(XmlSafetyError::TextTooLarge.into());
    }
    state.text_bytes = state.text_bytes.saturating_add(value.len());
    Ok(())
}
