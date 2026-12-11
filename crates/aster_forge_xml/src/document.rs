//! Source-backed, non-recursive XML document tree.

use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use aster_forge_utils::numbers::{u32_to_usize, u64_to_usize, usize_to_u32, usize_to_u64};

use crate::namespaces::NamespaceId;
use crate::syntax::XML_NAMESPACE_URI;
use crate::{ParseOptions, XmlError, XmlSafetyError, XmlSyntaxError, XmlSyntaxProblem};

mod builder;
mod nodes;

use builder::DocumentBuilder;
pub use nodes::{
    AttributeRef, Attributes, ChildElements, Children, DescendantElements, ElementRef, NodeRef,
    ProcessingInstructionRef,
};

const OWNED_VALUE_OFFSET: u64 = u64::MAX;

/// Stable identifier for a node in an [`XmlDocument`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(NonZeroU32);

impl NodeId {
    fn from_index(index: usize) -> Result<Self, XmlError> {
        let value = usize_to_u32(index, "XML node index")
            .ok()
            .and_then(|index| index.checked_add(1))
            .and_then(NonZeroU32::new)
            .ok_or(XmlSafetyError::TooManyElements)?;
        Ok(Self(value))
    }

    fn index(self) -> usize {
        stored_index(self.0.get() - 1, "XML node index")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScopeId(NonZeroU32);

impl ScopeId {
    fn from_index(index: usize) -> Result<Self, XmlError> {
        let value = usize_to_u32(index, "XML namespace scope index")
            .ok()
            .and_then(|index| index.checked_add(1))
            .and_then(NonZeroU32::new)
            .ok_or(XmlSyntaxError::new(XmlSyntaxProblem::TooMany {
                what: "namespace scopes",
            }))?;
        Ok(Self(value))
    }

    fn index(self) -> usize {
        stored_index(self.0.get() - 1, "XML namespace scope index")
    }
}

/// A byte range in the original XML source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSpan {
    /// Byte offset of the first byte of the spanned region.
    pub start: u64,
    /// Byte offset one past the last byte of the spanned region.
    pub end: u64,
}

impl SourceSpan {
    fn as_range(self, source_len: usize) -> Option<Range<usize>> {
        let start = u64_to_usize(self.start, "XML source span start").ok()?;
        let end = u64_to_usize(self.end, "XML source span end").ok()?;
        (start <= end && end <= source_len).then_some(start..end)
    }
}

#[derive(Debug, Clone, Copy)]
struct ValueRef {
    offset: u64,
    length: u32,
    owned_index: u32,
}

impl ValueRef {
    fn source(offset: u64, length: u32) -> Self {
        Self {
            offset,
            length,
            owned_index: 0,
        }
    }

    fn owned(index: u32, length: u32) -> Self {
        Self {
            offset: OWNED_VALUE_OFFSET,
            length,
            owned_index: index,
        }
    }
}

#[derive(Debug)]
struct ArenaNode {
    parent: Option<NodeId>,
    first_child: Option<NodeId>,
    last_child: Option<NodeId>,
    next_sibling: Option<NodeId>,
    kind: NodeKind,
}

#[derive(Debug)]
enum NodeKind {
    Element(ElementData),
    Text(ValueRef),
    CData(ValueRef),
    Comment(ValueRef),
    ProcessingInstruction {
        target: ValueRef,
        content: Option<ValueRef>,
    },
}

#[derive(Debug)]
struct ElementData {
    qualified_name: ValueRef,
    attributes: Range<u32>,
    namespace_scope: Option<ScopeId>,
    /// The attribute with the `xml:lang` in scope, this element's or an ancestor's: its index
    /// plus one.
    language: Option<NonZeroU32>,
    source: SourceSpan,
}

#[derive(Debug)]
struct AttributeData {
    qualified_name: ValueRef,
    value: ValueRef,
}

#[derive(Debug)]
struct NamespaceScope {
    parent: Option<ScopeId>,
    bindings: Range<u32>,
}

#[derive(Debug)]
struct NamespaceBinding {
    prefix: ValueRef,
    /// [`NamespaceId::NONE`] for `xmlns=""`.
    name: NamespaceId,
}

#[derive(Clone, Copy)]
struct ArenaView<'a> {
    source: &'a [u8],
    namespace_scopes: &'a [NamespaceScope],
    namespace_bindings: &'a [NamespaceBinding],
    namespace_names: &'a [Box<str>],
    owned_values: &'a [Box<str>],
}

impl<'a> ArenaView<'a> {
    fn value(self, value: ValueRef) -> &'a str {
        let resolved = self.checked_value(value);
        debug_assert!(resolved.is_some(), "invalid internal XML value reference");
        resolved.unwrap_or("")
    }

    fn checked_value(self, value: ValueRef) -> Option<&'a str> {
        let length = u32_to_usize(value.length, "XML value length").ok()?;
        if value.offset == OWNED_VALUE_OFFSET {
            let index = u32_to_usize(value.owned_index, "owned XML value index").ok()?;
            let value = self.owned_values.get(index)?.as_ref();
            return (value.len() == length).then_some(value);
        }

        let start = u64_to_usize(value.offset, "XML value offset").ok()?;
        let end = start.checked_add(length)?;
        std::str::from_utf8(self.source.get(start..end)?).ok()
    }

    /// Returns the bytes of a value without decoding it.
    fn value_bytes(self, value: ValueRef) -> Option<&'a [u8]> {
        let length = u32_to_usize(value.length, "XML value length").ok()?;
        if value.offset == OWNED_VALUE_OFFSET {
            let index = u32_to_usize(value.owned_index, "owned XML value index").ok()?;
            return Some(self.owned_values.get(index)?.as_bytes());
        }
        let start = u64_to_usize(value.offset, "XML value offset").ok()?;
        self.source.get(start..start.checked_add(length)?)
    }

    fn resolve_namespace(self, scope: Option<ScopeId>, prefix: &str) -> Option<&'a str> {
        self.namespace_name(self.resolve_namespace_id(scope, prefix)?)
    }

    /// Returns the id of the namespace bound to `prefix`, or `None` when there is none.
    fn resolve_namespace_id(self, scope: Option<ScopeId>, prefix: &str) -> Option<NamespaceId> {
        if let Ok(namespace) = self.checked_resolve_namespace(scope, prefix) {
            namespace
        } else {
            debug_assert!(false, "invalid internal XML namespace reference");
            None
        }
    }

    fn namespace_name(self, id: NamespaceId) -> Option<&'a str> {
        if id == NamespaceId::XML {
            return Some(XML_NAMESPACE_URI);
        }
        self.namespace_names
            .get(id.0.checked_sub(NamespaceId::FIRST_DECLARED)?)
            .map(AsRef::as_ref)
    }

    /// The bindings in `scope`, the innermost first.
    fn bindings(
        self,
        scope: Option<ScopeId>,
    ) -> impl Iterator<Item = Result<&'a NamespaceBinding, ()>> {
        let scopes = std::iter::successors(
            scope.map(|id| self.namespace_scopes.get(id.index()).ok_or(())),
            move |scope| {
                let parent = scope.as_ref().ok()?.parent?;
                Some(self.namespace_scopes.get(parent.index()).ok_or(()))
            },
        );
        scopes.flat_map(move |scope| {
            let bindings = scope.map_or(0..1, |scope| scope.bindings.clone());
            bindings.rev().map(move |index| {
                scope?;
                usize::try_from(index)
                    .ok()
                    .and_then(|index| self.namespace_bindings.get(index))
                    .ok_or(())
            })
        })
    }

    fn checked_resolve_namespace(
        self,
        scope: Option<ScopeId>,
        prefix: &str,
    ) -> Result<Option<NamespaceId>, ()> {
        if prefix == "xml" {
            return Ok(Some(NamespaceId::XML));
        }
        for binding in self.bindings(scope) {
            let binding = binding?;
            let bound = self.value_bytes(binding.prefix).ok_or(())?;
            if bound == prefix.as_bytes() {
                return Ok(Some(binding.name).filter(|name| *name != NamespaceId::NONE));
            }
        }
        Ok(None)
    }
}

/// An immutable XML tree whose nodes reference ranges in `source` whenever possible.
///
/// `S` may be `&[u8]`, `Arc<[u8]>`, `Vec<u8>`, or another byte container. Namespace names are the
/// exception: each is copied once, where it is declared, so that resolving a name does not read it
/// again.
#[derive(Debug)]
pub struct XmlDocument<S> {
    source: S,
    nodes: Box<[ArenaNode]>,
    attributes: Box<[AttributeData]>,
    namespace_scopes: Box<[NamespaceScope]>,
    namespace_bindings: Box<[NamespaceBinding]>,
    namespace_names: Box<[Box<str>]>,
    owned_values: Box<[Box<str>]>,
    root: NodeId,
}

/// A document borrowing its complete source buffer.
pub type BorrowedDocument<'a> = XmlDocument<&'a [u8]>;

/// A document sharing ownership of its source buffer.
pub type OwnedDocument = XmlDocument<Arc<[u8]>>;

impl<S: AsRef<[u8]>> XmlDocument<S> {
    /// Parses a complete XML document with the default bounded policy.
    ///
    /// # Errors
    ///
    /// Returns an error when the source violates the default safety policy, is malformed, or
    /// contains invalid XML data or encoding.
    pub fn parse(source: S) -> Result<Self, XmlError> {
        Self::parse_with_options(source, &ParseOptions::default())
    }

    /// Parses a complete XML document into a flat arena.
    ///
    /// # Errors
    ///
    /// Returns an error when `options` is invalid, the source exceeds a configured limit, or the
    /// XML is malformed or has invalid data or encoding.
    pub fn parse_with_options(source: S, options: &ParseOptions) -> Result<Self, XmlError> {
        options.safety.validate()?;
        if source.as_ref().len() > options.safety.max_input_bytes {
            return Err(XmlSafetyError::InputTooLarge.into());
        }

        let (
            nodes,
            attributes,
            namespace_scopes,
            namespace_bindings,
            namespace_names,
            owned_values,
            root,
        ) = {
            let mut builder = DocumentBuilder::new(source.as_ref(), options);
            builder.parse()?;
            let root = builder.root.ok_or(XmlSafetyError::Malformed)?;
            (
                builder.nodes.into_boxed_slice(),
                builder.attributes.into_boxed_slice(),
                builder.namespace_scopes.into_boxed_slice(),
                builder.namespace_bindings.into_boxed_slice(),
                builder.namespace_names.into_boxed_slice(),
                builder.owned_values.into_boxed_slice(),
                root,
            )
        };
        Ok(Self {
            source,
            nodes,
            attributes,
            namespace_scopes,
            namespace_bindings,
            namespace_names,
            owned_values,
            root,
        })
    }

    /// Returns the complete retained source buffer backing this document.
    pub fn source(&self) -> &[u8] {
        self.source.as_ref()
    }

    /// Consumes the document and returns the retained source buffer.
    pub fn into_source(self) -> S {
        self.source
    }

    /// Returns a borrowed view of the document's single root element.
    pub fn root(&self) -> ElementRef<'_, S> {
        ElementRef {
            document: self,
            id: self.root,
        }
    }

    /// Returns a borrowed view of the node with `id`, or `None` when the id is out of range.
    pub fn node(&self, id: NodeId) -> Option<NodeRef<'_, S>> {
        let node = self.nodes.get(id.index())?;
        Some(match &node.kind {
            NodeKind::Element(_) => NodeRef::Element(ElementRef { document: self, id }),
            NodeKind::Text(value) => NodeRef::Text(self.value(*value)),
            NodeKind::CData(value) => NodeRef::CData(self.value(*value)),
            NodeKind::Comment(value) => NodeRef::Comment(self.value(*value)),
            NodeKind::ProcessingInstruction { target, content } => {
                NodeRef::ProcessingInstruction(ProcessingInstructionRef {
                    target: self.value(*target),
                    content: content.map(|value| self.value(value)),
                })
            }
        })
    }

    /// Returns the total number of nodes stored in the arena.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Returns the number of values that could not be borrowed from the source and were
    /// pooled instead.
    ///
    /// Decoded entities, trimmed text, and other normalized values allocate here; all other
    /// values reference the retained source bytes.
    pub fn allocated_value_count(&self) -> usize {
        self.owned_values.len()
    }

    /// Writes the exact original document bytes to `writer`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the destination rejects the write.
    pub fn write_original<W: Write>(&self, mut writer: W) -> Result<(), XmlError> {
        writer.write_all(self.source())?;
        Ok(())
    }

    fn value(&self, value: ValueRef) -> &str {
        self.arena_view().value(value)
    }

    fn element_data(&self, id: NodeId) -> Option<&ElementData> {
        match &self.nodes.get(id.index())?.kind {
            NodeKind::Element(element) => Some(element),
            NodeKind::Text(_)
            | NodeKind::CData(_)
            | NodeKind::Comment(_)
            | NodeKind::ProcessingInstruction { .. } => None,
        }
    }

    fn resolve_namespace(&self, scope: Option<ScopeId>, prefix: &str) -> Option<&str> {
        self.arena_view().resolve_namespace(scope, prefix)
    }

    fn arena_view(&self) -> ArenaView<'_> {
        ArenaView {
            source: self.source.as_ref(),
            namespace_scopes: &self.namespace_scopes,
            namespace_bindings: &self.namespace_bindings,
            namespace_names: &self.namespace_names,
            owned_values: &self.owned_values,
        }
    }
}

impl XmlDocument<Arc<[u8]>> {
    /// Reads and parses a complete document with the default bounded policy.
    ///
    /// # Errors
    ///
    /// Returns an error when reading fails or the input violates the default XML safety and
    /// well-formedness contract.
    pub fn from_reader<R: Read>(reader: R) -> Result<Self, XmlError> {
        Self::from_reader_with_options(reader, &ParseOptions::default())
    }

    /// Reads at most one byte beyond the configured limit before parsing an owned document.
    ///
    /// # Errors
    ///
    /// Returns an error when `options` is invalid, reading fails, the input exceeds the byte limit,
    /// or the XML violates a configured safety or well-formedness rule.
    pub fn from_reader_with_options<R: Read>(
        reader: R,
        options: &ParseOptions,
    ) -> Result<Self, XmlError> {
        options.safety.validate()?;
        let read_limit = options.safety.max_input_bytes.saturating_add(1);
        let read_limit = usize_to_u64(read_limit, "XML reader byte limit").unwrap_or(u64::MAX);
        let mut reader = reader.take(read_limit);
        let mut source = Vec::new();
        reader.read_to_end(&mut source)?;
        if source.len() > options.safety.max_input_bytes {
            return Err(XmlSafetyError::InputTooLarge.into());
        }
        Self::parse_with_options(Arc::from(source), options)
    }
}

fn stored_index(value: u32, label: &'static str) -> usize {
    // Rust's supported platforms can represent every u32 as usize. Keep the checked Forge
    // conversion at the representation boundary and make malformed internal state fail indexing.
    u32_to_usize(value, label).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod layout_tests {
    #![expect(
        clippy::arithmetic_side_effects,
        clippy::let_underscore_must_use,
        reason = "test code: a panic fails the test"
    )]

    use std::fmt::Write as _;
    use std::mem::size_of_val;

    use super::*;

    fn arena_payload_bytes<S>(document: &XmlDocument<S>) -> usize {
        size_of_val(document.nodes.as_ref())
            + size_of_val(document.attributes.as_ref())
            + size_of_val(document.namespace_scopes.as_ref())
            + size_of_val(document.namespace_bindings.as_ref())
            + size_of_val(document.namespace_names.as_ref())
            + size_of_val(document.owned_values.as_ref())
            + document
                .owned_values
                .iter()
                .chain(&document.namespace_names)
                .map(|value| value.len())
                .sum::<usize>()
    }

    #[test]
    fn arena_view_rejects_invalid_value_ranges_and_namespace_indices() {
        let source = b"value\xFF";
        let owned_values = [Box::<str>::from("owned")];
        let scope = ScopeId::from_index(0).expect("scope id");
        let namespace_scopes = [NamespaceScope {
            parent: None,
            bindings: 0..1,
        }];
        let view = ArenaView {
            source,
            namespace_scopes: &namespace_scopes,
            namespace_bindings: &[],
            namespace_names: &[],
            owned_values: &owned_values,
        };

        assert_eq!(view.checked_value(ValueRef::source(0, 5)), Some("value"));
        assert_eq!(view.checked_value(ValueRef::owned(0, 5)), Some("owned"));
        assert_eq!(view.checked_value(ValueRef::source(5, 1)), None);
        assert_eq!(view.checked_value(ValueRef::source(u64::MAX, 2)), None);
        assert_eq!(view.checked_value(ValueRef::owned(1, 5)), None);
        assert_eq!(view.checked_value(ValueRef::owned(0, 4)), None);
        assert_eq!(view.checked_resolve_namespace(Some(scope), "p"), Err(()));
    }

    #[test]
    fn attribute_lookup_reports_invalid_internal_indices_without_indexing() {
        let document = BorrowedDocument::parse(br#"<root id="7"/>"#.as_slice())
            .expect("document should parse");
        let attribute = AttributeRef {
            element: document.root(),
            index: u32::MAX,
        };

        assert!(attribute.checked_data().is_none());
    }

    #[test]
    fn large_owned_document_payload_stays_below_six_times_input() {
        const RESPONSES: usize = 10_000;
        let mut source = String::from("<D:multistatus xmlns:D=\"DAV:\">");
        for index in 0..RESPONSES {
            let _ = write!(
                source,
                "<D:response><D:href>/files/{index}</D:href><D:propstat><D:prop><D:displayname>file-{index}</D:displayname><D:getcontentlength>{}</D:getcontentlength><D:getetag>&quot;etag-{index}&quot;</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                index * 1024
            );
        }
        source.push_str("</D:multistatus>");
        let input_bytes = source.len();
        let options = ParseOptions::new()
            .max_size(input_bytes)
            .max_elements(RESPONSES * 8 + 1);
        let document = XmlDocument::parse_with_options(Arc::from(source.into_bytes()), &options)
            .expect("large document");
        let retained_payload = input_bytes + arena_payload_bytes(&document);

        assert!(
            retained_payload <= input_bytes * 6,
            "retained payload {retained_payload} exceeds 6x input {input_bytes}"
        );
    }
}
