//! The stream reader's namespace scope and start-tag name checks.

use std::borrow::Cow;

use quick_xml::XmlVersion;
use quick_xml::events::BytesStart;

use super::CachedAttributeValue;
use crate::fragment::OuterBindings;
use crate::namespaces::{NamespaceTable, UnboundPrefix, has_duplicate_name};
use crate::syntax::{
    check_attribute_text, check_namespace_binding, duplicate_attribute, invalid_name,
    namespace_declaration_prefix, qualified_name_parts, split_qualified_name, unbound_prefix,
};
use crate::{XmlError, XmlSafetyError, XmlSyntaxError, XmlSyntaxProblem};

/// The namespace bindings and languages in scope at the current event.
pub(super) struct StreamNamespaces {
    table: NamespaceTable,
    /// For each open element, how many bindings are in scope outside it.
    outer: Vec<usize>,
    /// The last event was an empty element or an end tag, whose scope stays open while the caller
    /// inspects that event and closes when the next one is read.
    pending_pop: bool,
    /// The `xml:lang` values in scope, each with the depth of its element.
    languages: Vec<(usize, String)>,
}

impl StreamNamespaces {
    pub(super) const fn new(max_bindings: usize) -> Self {
        Self {
            table: NamespaceTable::new(max_bindings),
            outer: Vec::new(),
            pending_pop: false,
            languages: Vec::new(),
        }
    }

    pub(super) const fn table(&self) -> &NamespaceTable {
        &self.table
    }

    /// Whether a declaration outside the current element is in scope.
    pub(super) fn outer_bindings(&self) -> OuterBindings {
        if self.outer.last().is_some_and(|bindings| *bindings > 0) {
            OuterBindings::InScope
        } else {
            OuterBindings::Absent
        }
    }

    /// Closes the scope of the previous empty element or end tag.
    pub(super) fn close_pending(&mut self) {
        if self.pending_pop {
            self.pending_pop = false;
            if let Some(outer) = self.outer.pop() {
                self.table.close(outer);
            }
            let depth = self.outer.len();
            while self.languages.last().is_some_and(|(of, _)| *of > depth) {
                self.languages.pop();
            }
        }
    }

    /// Returns the `xml:lang` value in scope.
    pub(super) fn language(&self) -> Option<&str> {
        self.languages.last().map(|(_, language)| language.as_str())
    }

    /// Closes the current element's scope when the next event is read.
    pub(super) fn close_after_event(&mut self) {
        self.pending_pop = true;
    }

    /// Checks a start tag's names and declarations and opens its scope with the declarations
    /// bound.
    ///
    /// Every name is checked, and every declaration checked and bound, before any prefix is
    /// resolved, as the scanner and the documents do: a broken declaration is reported as itself
    /// rather than as the unbound prefix it leaves behind.
    pub(super) fn open_element(
        &mut self,
        start: &BytesStart<'_>,
        max_attributes: usize,
    ) -> Result<(), XmlError> {
        // Namespaces in XML 1.0 §7: "element and attribute names MUST match the production for
        // QName" (§4 `QName ::= PrefixedName | UnprefixedName`, both parts `NCName`, an XML 1.0
        // §2.3 `Name` without `:`). quick-xml checks neither element nor attribute names.
        qualified_name_parts(start.name().into_inner()).ok_or_else(invalid_name)?;
        self.outer.push(self.table.len());
        for (index, attribute) in start.attributes().enumerate() {
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            if index >= max_attributes {
                return Err(XmlSafetyError::TooManyAttributes.into());
            }
            let name = attribute.key.into_inner();
            qualified_name_parts(name).ok_or_else(invalid_name)?;
            let Some(prefix) = namespace_declaration_prefix(name) else {
                // `check_element` reports an invalid value, in the order it documents.
                if name == "xml:lang"
                    && let Ok(language) = attribute.normalized_value(XmlVersion::Explicit1_0)
                {
                    self.languages
                        .push((self.outer.len(), language.into_owned()));
                }
                continue;
            };
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            check_namespace_binding(prefix, &value).map_err(|problem| {
                XmlSyntaxError::new(XmlSyntaxProblem::NamespaceBinding(problem))
            })?;
            self.table.declare(prefix, &value)?;
        }
        Ok(())
    }

    /// Resolves a start tag opened by [`Self::open_element`]: returns the element's namespace
    /// name, checks that every prefix is bound and that no two attributes share an expanded name,
    /// and keeps the normalized attribute values that differ from the source in `cached`, in
    /// source order. A declaration's value is not kept: the scope holds it, and
    /// `StreamAttribute::value` normalizes it again only if asked.
    ///
    /// The order is the documents': the element's prefix, then each attribute's prefix and value
    /// in source order, then duplicate expanded names.
    pub(super) fn check_element(
        &self,
        start: &BytesStart<'_>,
        cached: &mut Vec<CachedAttributeValue>,
    ) -> Result<Option<&str>, XmlError> {
        check_attribute_text(start)?;
        let namespace = self
            .table
            .element_namespace(start.name().into_inner())
            .map_err(|UnboundPrefix| unbound_prefix())?;
        let mut expanded_names = Vec::new();
        for (index, attribute) in start.attributes().enumerate() {
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            let name = attribute.key.into_inner();
            if namespace_declaration_prefix(name).is_some() {
                continue;
            }
            if let (Some(prefix), local_name) = split_qualified_name(name) {
                let (id, _) = self.table.lookup(prefix).ok_or_else(unbound_prefix)?;
                expanded_names.push((id, local_name));
            }
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            if let Cow::Owned(value) = value {
                cached.push(CachedAttributeValue { index, value });
            }
        }
        if has_duplicate_name(&mut expanded_names) {
            return Err(duplicate_attribute());
        }
        Ok(namespace)
    }
}
