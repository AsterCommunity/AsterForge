//! The stream reader's namespace scope and start-tag name checks.
//!
//! Namespaces in XML 1.0 §2.3 compares namespace names as strings: "In a namespace declaration,
//! the URI reference is the normalized value of the attribute, so replacement of XML character and
//! entity references has already been done before any comparison." quick-xml's `NsReader` binds
//! every declaration to its raw attribute value, and checks the reserved bindings on that raw
//! value, before the event reaches this crate. Its scope gives `DA&#x56;:` where the documents give
//! `DAV:`, and it rejects the legal `xmlns:xml="http://www.w3.org/XML/1998/namespac&#x65;"`, which
//! no later step can undo. The stream reader therefore drives quick-xml's own
//! [`NamespaceResolver`] and binds each prefix to the normalized value, so everything that reads
//! the scope (`StreamName::namespace`, the expanded-name duplicate check, `capture_current`'s
//! inherited declarations) sees the value the documents see.

use std::borrow::Cow;

use quick_xml::XmlVersion;
use quick_xml::events::BytesStart;
use quick_xml::name::{
    Namespace, NamespaceError, NamespaceResolver, PrefixDeclaration, QName, ResolveResult,
};

use super::CachedAttributeValue;
use crate::syntax::{
    check_attribute_text, check_namespace_binding, check_unique_expanded_names, invalid_name,
    map_quick_xml_error, qualified_name_parts, split_qualified_name, unbound_prefix,
};
use crate::{XmlError, XmlSafetyError, XmlSyntaxError, XmlSyntaxProblem};

/// The namespace bindings in scope at the current event, each bound to its normalized value.
pub(super) struct StreamNamespaces {
    resolver: NamespaceResolver,
    /// The last event was an empty element or an end tag, whose scope stays open while the caller
    /// inspects that event and closes when the next one is read.
    pending_pop: bool,
    /// The `xml:lang` values in scope, each with the level of its element.
    languages: Vec<(u16, String)>,
}

impl StreamNamespaces {
    pub(super) fn new(max_bindings: usize) -> Self {
        let mut resolver = NamespaceResolver::default();
        resolver.set_max_namespace_bindings(max_bindings);
        Self {
            resolver,
            pending_pop: false,
            languages: Vec::new(),
        }
    }

    pub(super) const fn resolver(&self) -> &NamespaceResolver {
        &self.resolver
    }

    /// Closes the scope of the previous empty element or end tag.
    pub(super) fn close_pending(&mut self) {
        if self.pending_pop {
            self.resolver.pop();
            self.pending_pop = false;
            let level = self.resolver.level();
            while self.languages.last().is_some_and(|(of, _)| *of > level) {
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
        let level = self.resolver.level().checked_add(1).ok_or_else(|| {
            map_quick_xml_error(NamespaceError::TooDeeplyNested(usize::from(u16::MAX)).into())
        })?;
        self.resolver.set_level(level);
        for (index, attribute) in start.attributes().enumerate() {
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            if index >= max_attributes {
                return Err(XmlSafetyError::TooManyAttributes.into());
            }
            qualified_name_parts(attribute.key.into_inner()).ok_or_else(invalid_name)?;
            let Some(declaration) = attribute.key.as_namespace_binding() else {
                // `check_element` reports an invalid value, in the order it documents.
                if attribute.key.into_inner() == "xml:lang"
                    && let Ok(language) = attribute.normalized_value(XmlVersion::Explicit1_0)
                {
                    self.languages.push((level, language.into_owned()));
                }
                continue;
            };
            // Namespaces in XML 1.0 §3: "The attribute's normalized value MUST be either a URI
            // reference — the namespace name identifying the namespace — or an empty string."
            // The scope holds that normalized value; it borrows the source when the value has
            // no reference or whitespace to normalize.
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            let prefix = match declaration {
                PrefixDeclaration::Default => "",
                PrefixDeclaration::Named(prefix) => prefix,
            };
            check_namespace_binding(prefix, &value).map_err(|problem| {
                XmlSyntaxError::new(XmlSyntaxProblem::NamespaceBinding(problem))
            })?;
            // The shared rule has already rejected everything quick-xml's resolver rejects, so
            // `add` fails only on the binding limit.
            self.resolver
                .add(declaration, Namespace(&value))
                .map_err(|error| map_quick_xml_error(error.into()))?;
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
        // Namespaces in XML 1.0 §3: "Element names MUST NOT have the prefix xmlns." quick-xml's
        // resolver binds `xmlns` for its declarations; for an element it is unbound, as in the
        // scanner and the documents.
        if split_qualified_name(start.name().into_inner()).0 == Some("xmlns") {
            return Err(unbound_prefix());
        }
        let namespace = resolved(&self.resolver.resolve_element(start.name()).0)?;
        let mut expanded_names = Vec::new();
        for (index, attribute) in start.attributes().enumerate() {
            let attribute =
                attribute.map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            if attribute.key.as_namespace_binding().is_some() {
                continue;
            }
            let (namespace, local_name) = self.resolver.resolve_attribute(attribute.key);
            if let Some(namespace) = resolved(&namespace)? {
                expanded_names.push((namespace, local_name.into_inner()));
            }
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .map_err(|error| XmlError::from(XmlSyntaxError::parser(error)))?;
            if let Cow::Owned(value) = value {
                cached.push(CachedAttributeValue { index, value });
            }
        }
        check_unique_expanded_names(&mut expanded_names)?;
        Ok(namespace)
    }
}

/// Returns the namespace name of an element called `name`, or `None` when it is in no namespace.
pub(super) fn element_namespace<'a>(
    resolver: &'a NamespaceResolver,
    name: &str,
) -> Option<&'a str> {
    match resolver.resolve_element(QName(name)).0 {
        ResolveResult::Bound(namespace) => Some(namespace.into_inner()),
        ResolveResult::Unbound | ResolveResult::Unknown(_) => None,
    }
}

/// Maps a resolved prefix to its namespace name, or an unknown prefix to [`unbound_prefix`].
pub(super) fn resolved<'a>(result: &ResolveResult<'a>) -> Result<Option<&'a str>, XmlError> {
    match result {
        ResolveResult::Unbound => Ok(None),
        ResolveResult::Bound(namespace) => Ok(Some(namespace.into_inner())),
        ResolveResult::Unknown(_) => Err(unbound_prefix()),
    }
}
