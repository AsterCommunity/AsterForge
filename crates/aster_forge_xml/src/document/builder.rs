//! The single-pass builder that turns parser events into the document arena.

use std::borrow::Cow;
use std::num::NonZeroU32;

use aster_forge_utils::numbers::{usize_to_u32, usize_to_u64};
use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};

use crate::namespaces::{NamespaceId, has_duplicate_name};
use crate::syntax::{
    byte_order_mark_length, check_attribute_text, check_character_data, check_declaration_is_first,
    check_namespace_binding, check_text_outside_root, configure_reader, content_outside_root,
    decode_reference, duplicate_attribute, invalid_name, map_quick_xml_error_at,
    qualified_name_parts, split_qualified_name, trim_xml_whitespace, unbound_prefix,
};
use crate::{ParseOptions, XmlError, XmlSafetyError, XmlSyntaxError, XmlSyntaxProblem};

use super::{
    ArenaNode, ArenaView, AttributeData, ElementData, NamespaceBinding, NamespaceScope, NodeId,
    NodeKind, ScopeId, SourceSpan, ValueRef, stored_index,
};

pub(super) struct DocumentBuilder<'a> {
    source: &'a [u8],
    options: &'a ParseOptions,
    pub(super) nodes: Vec<ArenaNode>,
    pub(super) attributes: Vec<AttributeData>,
    pub(super) namespace_scopes: Vec<NamespaceScope>,
    pub(super) namespace_bindings: Vec<NamespaceBinding>,
    pub(super) namespace_names: Vec<Box<str>>,
    pub(super) owned_values: Vec<Box<str>>,
    open: Vec<NodeId>,
    pub(super) root: Option<NodeId>,
    root_complete: bool,
    element_count: usize,
    text_bytes: usize,
    event_count: usize,
    /// Character data read since the last markup. Text and references are separate parser
    /// events, but one run of character data is one text node.
    pending_text: Option<Cow<'a, str>>,
}

impl<'a> DocumentBuilder<'a> {
    pub(super) fn new(source: &'a [u8], options: &'a ParseOptions) -> Self {
        Self {
            source,
            options,
            nodes: Vec::new(),
            attributes: Vec::new(),
            namespace_scopes: Vec::new(),
            namespace_bindings: Vec::new(),
            namespace_names: Vec::new(),
            owned_values: Vec::new(),
            open: Vec::new(),
            root: None,
            root_complete: false,
            element_count: 0,
            text_bytes: 0,
            event_count: 0,
            pending_text: None,
        }
    }

    pub(super) fn parse(&mut self) -> Result<(), XmlError> {
        let mut reader = Reader::from_reader(self.source);
        configure_reader(reader.config_mut());
        reader.config_mut().check_end_names = true;
        let mark = byte_order_mark_length(self.source);
        loop {
            // Positions lie within the source, whose length fits a `u64`, so neither addition
            // saturates.
            let event_start = reader.buffer_position().saturating_add(mark);
            let event = reader.read_event().map_err(|error| {
                map_quick_xml_error_at(error, reader.error_position(), self.source)
            })?;
            let event_end = reader.buffer_position().saturating_add(mark);
            if !matches!(event, Event::Eof) {
                self.count_event()?;
            }
            if !matches!(event, Event::Text(_) | Event::GeneralRef(_)) {
                self.flush_text()?;
            }
            match event {
                Event::Start(start) => {
                    self.start_element(&reader, &start, event_start, event_end)?;
                }
                Event::Empty(start) => {
                    self.empty_element(&reader, &start, event_start, event_end)?;
                }
                Event::End(_) => self.end_element(event_end)?,
                Event::Text(text) => {
                    let raw = text.as_ref();
                    if self.open.is_empty() {
                        check_text_outside_root(raw)?;
                    }
                    check_character_data(raw)?;
                    self.push_text(text.xml10_content())?;
                }
                Event::CData(_) | Event::GeneralRef(_) if self.open.is_empty() => {
                    return Err(content_outside_root());
                }
                Event::CData(text) => self.cdata_node(text.xml10_content())?,
                Event::Comment(comment) => {
                    let value = self.source_value(comment.as_ref())?;
                    self.push_content(NodeKind::Comment(value))?;
                }
                Event::PI(pi) => {
                    let target = self.source_value(pi.target())?;
                    let content = pi
                        .content()
                        .trim_start_matches(|character: char| character.is_ascii_whitespace());
                    let content = (!content.is_empty())
                        .then(|| self.source_value(content))
                        .transpose()?;
                    self.push_content(NodeKind::ProcessingInstruction { target, content })?;
                }
                Event::GeneralRef(reference) => {
                    self.push_text(Cow::Owned(decode_reference(&reference)?.into_owned()))?;
                }
                Event::Decl(_) => check_declaration_is_first(self.event_count)?,
                // Every document type declaration is refused ([`XmlSafetyError::ExternalEntity`]).
                Event::DocType(_) => return Err(XmlSafetyError::ExternalEntity.into()),
                Event::Eof => {
                    if !self.open.is_empty() || !self.root_complete {
                        return Err(XmlSafetyError::Malformed.into());
                    }
                    return Ok(());
                }
            }
        }
    }

    fn start_element(
        &mut self,
        reader: &Reader<&[u8]>,
        start: &BytesStart<'a>,
        source_start: u64,
        source_end: u64,
    ) -> Result<(), XmlError> {
        self.check_element()?;
        let id = self.build_element(reader, start, source_start, source_end)?;
        self.open.push(id);
        Ok(())
    }

    fn empty_element(
        &mut self,
        reader: &Reader<&[u8]>,
        start: &BytesStart<'a>,
        source_start: u64,
        source_end: u64,
    ) -> Result<(), XmlError> {
        self.check_element()?;
        self.build_element(reader, start, source_start, source_end)?;
        if self.open.is_empty() {
            self.root_complete = true;
        }
        Ok(())
    }

    fn end_element(&mut self, source_end: u64) -> Result<(), XmlError> {
        let id = self.open.pop().ok_or(XmlSafetyError::Malformed)?;
        let NodeKind::Element(element) = &mut self
            .nodes
            .get_mut(id.index())
            .ok_or(XmlSafetyError::Malformed)?
            .kind
        else {
            return Err(XmlSafetyError::Malformed.into());
        };
        element.source.end = source_end;
        if self.open.is_empty() {
            self.root_complete = true;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Element construction keeps namespace scopes, attributes, source spans, and arena \
                  links atomic."
    )]
    fn build_element(
        &mut self,
        _reader: &Reader<&[u8]>,
        start: &BytesStart<'a>,
        source_start: u64,
        source_end: u64,
    ) -> Result<NodeId, XmlError> {
        if self.open.is_empty() && self.root_complete {
            return Err(XmlSafetyError::Malformed.into());
        }
        let start_name = start.name();
        let qualified_name = start_name.as_ref();
        let (prefix, _) = qualified_name_parts(qualified_name).ok_or_else(invalid_name)?;
        let parent = self
            .open
            .last()
            .and_then(|id| self.nodes.get(id.index()))
            .map(|node| &node.kind);
        let (parent_scope, mut language) = match parent {
            Some(NodeKind::Element(element)) => (element.namespace_scope, element.language),
            Some(
                NodeKind::Text(_)
                | NodeKind::CData(_)
                | NodeKind::Comment(_)
                | NodeKind::ProcessingInstruction { .. },
            )
            | None => (None, None),
        };
        let mut active_bindings = self.arena_view().bindings(parent_scope).count();
        let binding_start = arena_len(self.namespace_bindings.len(), "namespace bindings")?;
        let mut attribute_count = 0usize;
        for attribute in start.attributes() {
            attribute_count = attribute_count
                .checked_add(1)
                .ok_or(XmlSafetyError::TooManyAttributes)?;
            if attribute_count > self.options.safety.max_attributes_per_element {
                return Err(XmlSafetyError::TooManyAttributes.into());
            }
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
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
                let prefix_value = if namespace_prefix.is_empty() {
                    ValueRef::source(0, 0)
                } else {
                    self.source_value(namespace_prefix)?
                };
                active_bindings = active_bindings
                    .checked_add(1)
                    .ok_or(XmlSafetyError::TooManyNamespaces)?;
                if active_bindings > self.options.safety.max_namespace_bindings {
                    return Err(XmlSafetyError::TooManyNamespaces.into());
                }
                let name = self.namespace_id(&uri, binding_start, parent_scope);
                self.namespace_bindings.push(NamespaceBinding {
                    prefix: prefix_value,
                    name,
                });
            }
        }
        let binding_end = arena_len(self.namespace_bindings.len(), "namespace bindings")?;
        let namespace_scope = if binding_start == binding_end {
            parent_scope
        } else {
            let id = ScopeId::from_index(self.namespace_scopes.len())?;
            self.namespace_scopes.push(NamespaceScope {
                parent: parent_scope,
                bindings: binding_start..binding_end,
            });
            Some(id)
        };
        check_attribute_text(start)?;
        if let Some(prefix) = prefix
            && self
                .arena_view()
                .resolve_namespace_id(namespace_scope, prefix)
                .is_none()
        {
            return Err(unbound_prefix());
        }

        let first_attribute = self.attributes.len();
        let attribute_start = arena_len(first_attribute, "attributes")?;
        for attribute in start.attributes() {
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            let name = attribute.key.as_ref();
            if name == "xmlns" || name.starts_with("xmlns:") {
                continue;
            }
            let (prefix, _) = split_qualified_name(name);
            if let Some(prefix) = prefix
                && prefix != "xml"
                && self
                    .arena_view()
                    .resolve_namespace_id(namespace_scope, prefix)
                    .is_none()
            {
                return Err(unbound_prefix());
            }
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            if name == "xml:lang" {
                // The attribute's own index, plus one.
                language = NonZeroU32::new(
                    arena_len(self.attributes.len(), "attributes")?.saturating_add(1),
                );
            }
            let qualified_name = self.source_value(name)?;
            let value = self.cow_value(value)?;
            self.attributes.push(AttributeData {
                qualified_name,
                value,
            });
        }
        let attribute_end = arena_len(self.attributes.len(), "attributes")?;
        self.check_unique_attributes(namespace_scope, first_attribute)?;
        let qualified_name = self.source_value(qualified_name)?;
        let id = self.push_node(NodeKind::Element(ElementData {
            qualified_name,
            attributes: attribute_start..attribute_end,
            namespace_scope,
            language,
            source: SourceSpan {
                start: source_start,
                end: source_end,
            },
        }))?;
        if self.root.is_none() {
            self.root = Some(id);
        }
        Ok(id)
    }

    fn check_unique_attributes(
        &self,
        scope: Option<ScopeId>,
        first_attribute: usize,
    ) -> Result<(), XmlError> {
        let view = self.arena_view();
        let mut expanded_names = Vec::new();
        for attribute in self.attributes.iter().skip(first_attribute) {
            let (prefix, local_name) = split_qualified_name(view.value(attribute.qualified_name));
            if let Some(prefix) = prefix {
                let id = view
                    .resolve_namespace_id(scope, prefix)
                    .ok_or_else(unbound_prefix)?;
                expanded_names.push((id, local_name));
            }
        }
        if has_duplicate_name(&mut expanded_names) {
            return Err(duplicate_attribute());
        }
        Ok(())
    }

    /// Returns the id of a namespace name declared by the current start tag, whose earlier
    /// declarations begin at `first_binding`. A name already in scope keeps its id.
    fn namespace_id(
        &mut self,
        name: &str,
        first_binding: u32,
        parent_scope: Option<ScopeId>,
    ) -> NamespaceId {
        if name.is_empty() {
            return NamespaceId::NONE;
        }
        let view = self.arena_view();
        let first_binding = stored_index(first_binding, "XML namespace binding index");
        let own = self.namespace_bindings.iter().skip(first_binding);
        let known = own
            .chain(view.bindings(parent_scope).filter_map(Result::ok))
            .map(|binding| binding.name)
            .find(|id| view.namespace_name(*id) == Some(name));
        known.unwrap_or_else(|| {
            // A `Vec`'s length is at most `isize::MAX`, so the addition never saturates.
            let id = NamespaceId(
                self.namespace_names
                    .len()
                    .saturating_add(NamespaceId::FIRST_DECLARED),
            );
            self.namespace_names.push(name.into());
            id
        })
    }

    fn check_element(&mut self) -> Result<(), XmlError> {
        let depth = self
            .open
            .len()
            .checked_add(1)
            .ok_or(XmlSafetyError::TooDeep)?;
        if depth > self.options.safety.max_depth {
            return Err(XmlSafetyError::TooDeep.into());
        }
        self.element_count = self
            .element_count
            .checked_add(1)
            .ok_or(XmlSafetyError::TooManyElements)?;
        if self.element_count > self.options.safety.max_elements {
            return Err(XmlSafetyError::TooManyElements.into());
        }
        Ok(())
    }

    fn count_event(&mut self) -> Result<(), XmlError> {
        self.event_count = self
            .event_count
            .checked_add(1)
            .ok_or(XmlSafetyError::TooManyEvents)?;
        if self.event_count > self.options.safety.max_events {
            return Err(XmlSafetyError::TooManyEvents.into());
        }
        Ok(())
    }

    /// Adds one piece of character data to the current run.
    fn push_text(&mut self, value: Cow<'a, str>) -> Result<(), XmlError> {
        self.count_text(value.len())?;
        match &mut self.pending_text {
            Some(pending) => pending.to_mut().push_str(&value),
            None => self.pending_text = Some(value),
        }
        Ok(())
    }

    /// Ends the current run of character data: it becomes one text node, trimmed once if
    /// [`ParseOptions::whitespace`] is [`Whitespace::Trimmed`](crate::Whitespace::Trimmed).
    fn flush_text(&mut self) -> Result<(), XmlError> {
        let Some(value) = self.pending_text.take() else {
            return Ok(());
        };
        self.content_node(value, NodeKind::Text)
    }

    fn cdata_node(&mut self, value: Cow<'_, str>) -> Result<(), XmlError> {
        self.count_text(value.len())?;
        self.content_node(value, NodeKind::CData)
    }

    fn count_text(&mut self, length: usize) -> Result<(), XmlError> {
        self.text_bytes = self
            .text_bytes
            .checked_add(length)
            .ok_or(XmlSafetyError::TextTooLarge)?;
        if self.text_bytes > self.options.safety.max_text_bytes {
            return Err(XmlSafetyError::TextTooLarge.into());
        }
        Ok(())
    }

    /// Adds a text or CDATA node, `node` being [`NodeKind::Text`] or [`NodeKind::CData`].
    fn content_node(
        &mut self,
        value: Cow<'_, str>,
        node: fn(ValueRef) -> NodeKind,
    ) -> Result<(), XmlError> {
        let value = if self.options.whitespace == crate::Whitespace::Trimmed {
            match value {
                Cow::Borrowed(value) => Cow::Borrowed(trim_xml_whitespace(value)),
                Cow::Owned(value) => Cow::Owned(trim_xml_whitespace(&value).to_owned()),
            }
        } else {
            value
        };
        // Outside the root `parse` has already allowed only `S` whitespace, which is not kept.
        if value.is_empty() || self.open.is_empty() {
            return Ok(());
        }
        let value = self.cow_value(value)?;
        self.push_content(node(value))?;
        Ok(())
    }

    fn push_content(&mut self, kind: NodeKind) -> Result<(), XmlError> {
        if self.open.is_empty() {
            return Ok(());
        }
        self.push_node(kind).map(|_| ())
    }

    fn push_node(&mut self, kind: NodeKind) -> Result<NodeId, XmlError> {
        let id = NodeId::from_index(self.nodes.len())?;
        let parent = self.open.last().copied();
        self.nodes.push(ArenaNode {
            parent,
            first_child: None,
            last_child: None,
            next_sibling: None,
            kind,
        });
        if let Some(parent) = parent {
            let parent = self
                .nodes
                .get_mut(parent.index())
                .ok_or(XmlSafetyError::Malformed)?;
            let previous = parent.last_child.replace(id);
            if previous.is_none() {
                parent.first_child = Some(id);
            }
            if let Some(previous) =
                previous.and_then(|previous| self.nodes.get_mut(previous.index()))
            {
                previous.next_sibling = Some(id);
            }
        }
        Ok(id)
    }

    fn source_value(&self, value: &str) -> Result<ValueRef, XmlError> {
        let source_start = self.source.as_ptr() as usize;
        let value_start = value.as_ptr() as usize;
        let offset = value_start
            .checked_sub(source_start)
            .filter(|offset| offset.saturating_add(value.len()) <= self.source.len())
            .ok_or(XmlSyntaxError::new(XmlSyntaxProblem::OutsideSource))?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the conversion's `UtilsError` only restates that the offset exceeds `u64`, \
                      which `InputTooLarge` names"
        )]
        let offset =
            usize_to_u64(offset, "XML value offset").map_err(|_| XmlSafetyError::InputTooLarge)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the conversion's `UtilsError` only restates that the length exceeds the \
                      arena's `u32` range, which `InputTooLarge` names"
        )]
        let length = usize_to_u32(value.len(), "XML value length")
            .map_err(|_| XmlSafetyError::InputTooLarge)?;
        Ok(ValueRef::source(offset, length))
    }

    fn cow_value(&mut self, value: Cow<'_, str>) -> Result<ValueRef, XmlError> {
        match value {
            Cow::Borrowed(value) => self.source_value(value),
            Cow::Owned(value) => {
                let index = arena_len(self.owned_values.len(), "owned XML values")?;
                #[expect(
                    clippy::map_err_ignore,
                    reason = "the conversion's `UtilsError` only restates that the value exceeds \
                              the arena's index range, which `InputTooLarge` names"
                )]
                let length = usize_to_u32(value.len(), "owned XML value length")
                    .map_err(|_| XmlSafetyError::InputTooLarge)?;
                self.owned_values.push(value.into_boxed_str());
                Ok(ValueRef::owned(index, length))
            }
        }
    }

    fn arena_view(&self) -> ArenaView<'_> {
        ArenaView {
            source: self.source,
            namespace_scopes: &self.namespace_scopes,
            namespace_bindings: &self.namespace_bindings,
            namespace_names: &self.namespace_names,
            owned_values: &self.owned_values,
        }
    }
}

fn arena_len(length: usize, label: &'static str) -> Result<u32, XmlError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the conversion's `UtilsError` only restates that the arena is full, which \
                  `TooMany` names with the same label"
    )]
    usize_to_u32(length, label)
        .map_err(|_| XmlSyntaxError::new(XmlSyntaxProblem::TooMany { what: label }).into())
}
