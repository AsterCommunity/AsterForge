//! Borrowed views over document nodes, attributes, and their iterators.

use std::borrow::Cow;

use crate::syntax::split_qualified_name;

use super::{AttributeData, NodeId, XmlDocument, stored_index};

/// A borrowed view of an element node.
pub struct ElementRef<'document, S> {
    pub(super) document: &'document XmlDocument<S>,
    pub(super) id: NodeId,
}

impl<S> Copy for ElementRef<'_, S> {}

impl<S> Clone for ElementRef<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'document, S: AsRef<[u8]>> ElementRef<'document, S> {
    /// Returns the stable arena identifier of this element.
    #[must_use]
    pub fn id(self) -> NodeId {
        self.id
    }

    /// Returns the parent element, or `None` for the document root.
    #[must_use]
    pub fn parent(self) -> Option<ElementRef<'document, S>> {
        self.document
            .nodes
            .get(self.id.index())?
            .parent
            .map(|id| ElementRef {
                document: self.document,
                id,
            })
    }

    #[must_use]
    /// Returns the element's qualified tag name exactly as written in the source, including
    /// any namespace prefix (for example `D:propstat`).
    pub fn qualified_name(self) -> &'document str {
        let Some(data) = self.document.element_data(self.id) else {
            return "";
        };
        self.document.value(data.qualified_name)
    }

    /// Returns the namespace prefix written on the tag name, if any.
    #[must_use]
    pub fn prefix(self) -> Option<&'document str> {
        split_qualified_name(self.qualified_name()).0
    }

    /// Returns the local part of the tag name without any namespace prefix.
    #[must_use]
    pub fn name(self) -> &'document str {
        split_qualified_name(self.qualified_name()).1
    }

    /// Resolves the element's namespace URI from the in-scope namespace declarations, or
    /// `None` when the element is unprefixed and no default namespace is in scope.
    #[must_use]
    pub fn namespace(self) -> Option<&'document str> {
        let data = self.document.element_data(self.id)?;
        self.document
            .resolve_namespace(data.namespace_scope, self.prefix().unwrap_or(""))
    }

    /// Returns the exact source bytes spanned by this element, including both tags and all
    /// content between them.
    #[must_use]
    pub fn raw_xml(self) -> &'document [u8] {
        let Some(data) = self.document.element_data(self.id) else {
            return &[];
        };
        let Some(range) = data.source.as_range(self.document.source().len()) else {
            return &[];
        };
        self.document.source().get(range).unwrap_or(&[])
    }

    /// Resolves the prefix of `qualified_name`, or the default namespace for a name without one,
    /// in the scope outside this element.
    pub(crate) fn outer_namespace(self, qualified_name: &str) -> Option<&'document str> {
        let scope = self
            .parent()
            .and_then(|parent| self.document.element_data(parent.id))
            .and_then(|data| data.namespace_scope);
        let prefix = split_qualified_name(qualified_name).0.unwrap_or("");
        self.document.resolve_namespace(scope, prefix)
    }

    /// Returns the `xml:lang` value this element inherits from its nearest ancestor that has one.
    pub(crate) fn inherited_language(self) -> Option<&'document str> {
        let index = self.document.element_data(self.parent()?.id)?.language?;
        let index = stored_index(index.get() - 1, "XML attribute index");
        let attribute = self.document.attributes.get(index)?;
        Some(self.document.value(attribute.value))
    }

    /// Returns an iterator over this element's written attributes in source order.
    #[must_use]
    pub fn attributes(self) -> Attributes<'document, S> {
        let range = self
            .document
            .element_data(self.id)
            .map(|data| data.attributes.clone())
            .unwrap_or(0..0);
        Attributes {
            element: self,
            indices: range,
        }
    }

    /// Returns the value of the first attribute whose qualified name equals
    /// `qualified_name`.
    pub fn attribute(self, qualified_name: &str) -> Option<&'document str> {
        self.attributes()
            .find(|attribute| attribute.qualified_name() == qualified_name)
            .map(AttributeRef::value)
    }

    /// Returns the value of the first attribute whose local name is `name` and whose
    /// resolved namespace equals `namespace`; pass `None` to match unprefixed attributes.
    pub fn attribute_ns(self, name: &str, namespace: Option<&str>) -> Option<&'document str> {
        self.attributes()
            .find(|attribute| attribute.name() == name && attribute.namespace() == namespace)
            .map(AttributeRef::value)
    }

    /// Returns an iterator over this element's direct child nodes in document order.
    #[must_use]
    pub fn children(self) -> Children<'document, S> {
        Children {
            document: self.document,
            next: self
                .document
                .nodes
                .get(self.id.index())
                .and_then(|node| node.first_child),
        }
    }

    /// Returns an iterator over this element's direct child elements in document order.
    #[must_use]
    pub fn child_elements(self) -> ChildElements<'document, S> {
        ChildElements {
            children: self.children(),
        }
    }

    /// Returns the first direct child element whose local tag name equals `name`.
    #[must_use]
    pub fn get_child(self, name: &str) -> Option<ElementRef<'document, S>> {
        self.child_elements().find(|element| element.name() == name)
    }

    /// Returns the first direct child element whose local tag name is `name` and whose
    /// resolved namespace is `namespace`.
    #[must_use]
    pub fn get_child_ns(self, name: &str, namespace: &str) -> Option<ElementRef<'document, S>> {
        self.child_elements()
            .find(|element| element.name() == name && element.namespace() == Some(namespace))
    }

    /// Returns an iterator over this element and then its descendant elements, depth-first in
    /// document order (pre-order). The first item is always `self`; skip it for strict
    /// descendants.
    ///
    /// ```
    /// # use aster_forge_xml::BorrowedDocument;
    /// let document = BorrowedDocument::parse(b"<a><b><c/></b><d/></a>".as_slice())?;
    /// let names: Vec<_> = document.root().descendants().map(|element| element.name()).collect();
    /// assert_eq!(names, ["a", "b", "c", "d"]);
    /// # Ok::<(), aster_forge_xml::XmlError>(())
    /// ```
    #[must_use]
    pub fn descendants(self) -> DescendantElements<'document, S> {
        DescendantElements { stack: vec![self] }
    }

    /// Concatenates this element's direct text and CDATA children, or `None` when the
    /// element has no text content.
    #[must_use]
    pub fn text(self) -> Option<Cow<'document, str>> {
        let mut values = self.children().filter_map(|node| match node {
            NodeRef::Text(text) | NodeRef::CData(text) => Some(text),
            NodeRef::Element(_) | NodeRef::Comment(_) | NodeRef::ProcessingInstruction(_) => None,
        });
        let first = values.next()?;
        match values.next() {
            None => Some(Cow::Borrowed(first)),
            Some(second) => {
                let mut output = String::with_capacity(first.len().saturating_add(second.len()));
                output.push_str(first);
                output.push_str(second);
                values.for_each(|value| output.push_str(value));
                Some(Cow::Owned(output))
            }
        }
    }
}

/// A borrowed XML node view.
pub enum NodeRef<'document, S> {
    /// A child element node.
    Element(ElementRef<'document, S>),
    /// Character data resolved from a text node.
    Text(&'document str),
    /// Literal character data from a CDATA section.
    CData(&'document str),
    /// A comment's verbatim content.
    Comment(&'document str),
    /// A processing instruction with its target and optional content.
    ProcessingInstruction(ProcessingInstructionRef<'document>),
}

impl<S> Copy for NodeRef<'_, S> {}

impl<S> Clone for NodeRef<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

/// A borrowed processing instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessingInstructionRef<'a> {
    /// The `<?target ...?>` target name.
    pub target: &'a str,
    /// The instruction payload, or `None` when no non-empty content follows the target.
    pub content: Option<&'a str>,
}

/// Iterator over an element's direct child nodes in document order.
pub struct Children<'document, S> {
    document: &'document XmlDocument<S>,
    next: Option<NodeId>,
}

impl<'document, S: AsRef<[u8]>> Iterator for Children<'document, S> {
    type Item = NodeRef<'document, S>;

    fn next(&mut self) -> Option<Self::Item> {
        let id = self.next?;
        self.next = self
            .document
            .nodes
            .get(id.index())
            .and_then(|node| node.next_sibling);
        self.document.node(id)
    }
}

/// Iterator over an element's direct child elements in document order.
pub struct ChildElements<'document, S> {
    children: Children<'document, S>,
}

impl<'document, S: AsRef<[u8]>> Iterator for ChildElements<'document, S> {
    type Item = ElementRef<'document, S>;

    fn next(&mut self) -> Option<Self::Item> {
        self.children.find_map(|node| match node {
            NodeRef::Element(element) => Some(element),
            NodeRef::Text(_)
            | NodeRef::CData(_)
            | NodeRef::Comment(_)
            | NodeRef::ProcessingInstruction(_) => None,
        })
    }
}

/// Iterator over descendant elements in depth-first document order.
pub struct DescendantElements<'document, S> {
    stack: Vec<ElementRef<'document, S>>,
}

impl<'document, S: AsRef<[u8]>> Iterator for DescendantElements<'document, S> {
    type Item = ElementRef<'document, S>;

    fn next(&mut self) -> Option<Self::Item> {
        let element = self.stack.pop()?;
        let child_start = self.stack.len();
        self.stack.extend(element.child_elements());
        if let Some(children) = self.stack.get_mut(child_start..) {
            children.reverse();
        }
        Some(element)
    }
}

/// Iterator over an element's written attributes in source order.
pub struct Attributes<'document, S> {
    element: ElementRef<'document, S>,
    indices: std::ops::Range<u32>,
}

impl<'document, S: AsRef<[u8]>> Iterator for Attributes<'document, S> {
    type Item = AttributeRef<'document, S>;

    fn next(&mut self) -> Option<Self::Item> {
        self.indices.next().map(|index| AttributeRef {
            element: self.element,
            index,
        })
    }
}

/// A borrowed view of one attribute belonging to an element.
pub struct AttributeRef<'document, S> {
    pub(super) element: ElementRef<'document, S>,
    pub(super) index: u32,
}

impl<S> Copy for AttributeRef<'_, S> {}

impl<S> Clone for AttributeRef<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'document, S: AsRef<[u8]>> AttributeRef<'document, S> {
    fn data(self) -> Option<&'document AttributeData> {
        let data = self.checked_data();
        debug_assert!(data.is_some(), "invalid internal XML attribute index");
        data
    }

    pub(super) fn checked_data(self) -> Option<&'document AttributeData> {
        self.document()
            .attributes
            .get(stored_index(self.index, "XML attribute index"))
    }

    fn document(self) -> &'document XmlDocument<S> {
        self.element.document
    }

    /// Returns the attribute's qualified name exactly as written in the source.
    #[must_use]
    pub fn qualified_name(self) -> &'document str {
        self.data()
            .map_or("", |data| self.document().value(data.qualified_name))
    }

    /// Returns the namespace prefix written on the attribute name, if any.
    #[must_use]
    pub fn prefix(self) -> Option<&'document str> {
        split_qualified_name(self.qualified_name()).0
    }

    /// Returns the local part of the attribute name without any namespace prefix.
    #[must_use]
    pub fn name(self) -> &'document str {
        split_qualified_name(self.qualified_name()).1
    }

    /// Resolves the attribute's namespace URI from the owning element's in-scope
    /// declarations, or `None` when the attribute is unprefixed.
    #[must_use]
    pub fn namespace(self) -> Option<&'document str> {
        let prefix = self.prefix()?;
        let scope = self
            .document()
            .element_data(self.element.id)
            .and_then(|element| element.namespace_scope);
        self.document().resolve_namespace(scope, prefix)
    }

    /// Returns the attribute value after XML attribute-value normalization and entity
    /// decoding.
    #[must_use]
    pub fn value(self) -> &'document str {
        self.data()
            .map_or("", |data| self.document().value(data.value))
    }
}
