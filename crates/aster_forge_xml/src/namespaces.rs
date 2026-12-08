//! Namespace bindings in scope, for the scanner, the stream reader and the writer.
//!
//! Namespaces in XML 1.0 §2.3 compares namespace names as strings: "In a namespace declaration,
//! the URI reference is the normalized value of the attribute, so replacement of XML character and
//! entity references has already been done before any comparison." Every user binds the normalized
//! value, so `xmlns:D="DA&#x56;:"` is `DAV:` everywhere. quick-xml's `NsReader` binds the raw value.
//!
//! A namespace name can be as long as the document, and many names can use one binding. So a name
//! is compared once, when it is declared, and gets a [`NamespaceId`]; everything after that
//! compares ids. The documents keep their bindings in their arena and number them the same way.

use crate::XmlSafetyError;
use crate::syntax::{XML_NAMESPACE_URI, XMLNS_NAMESPACE_URI, split_qualified_name};

/// Stands for a namespace name. Two bindings in scope together have the same id if and only if
/// they have the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NamespaceId(pub(crate) usize);

impl NamespaceId {
    /// No namespace.
    pub(crate) const NONE: Self = Self(0);
    /// The namespace of the `xml` prefix.
    pub(crate) const XML: Self = Self(1);
    /// The namespace of namespace declarations.
    pub(crate) const XMLNS: Self = Self(2);
    /// The first id of a declared name.
    pub(crate) const FIRST_DECLARED: usize = 3;
}

/// Compares two names, the lengths first.
pub(crate) fn same_name(left: &[u8], right: &[u8]) -> bool {
    #[cfg(test)]
    work::add(if left.len() == right.len() {
        left.len()
    } else {
        1
    });
    left == right
}

/// Returns whether one element has two attributes with the same expanded name (Namespaces in XML
/// 1.0 §6.3). `names` holds the namespace and the local name of each.
pub(crate) fn has_duplicate_name(names: &mut [(NamespaceId, &str)]) -> bool {
    names.sort_unstable();
    names.windows(2).any(|pair| pair[0] == pair[1])
}

/// A name has a prefix that no declaration in scope binds. Each user reports it as its own error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnboundPrefix;

#[derive(Debug)]
struct Binding {
    /// Empty for the default namespace.
    prefix: String,
    /// Empty for `xmlns=""`.
    name: String,
    id: NamespaceId,
}

/// The bindings in scope, the innermost last.
#[derive(Debug)]
pub(crate) struct NamespaceTable {
    bindings: Vec<Binding>,
    max_bindings: usize,
    next_id: usize,
}

impl NamespaceTable {
    pub(crate) const fn new(max_bindings: usize) -> Self {
        Self {
            bindings: Vec::new(),
            max_bindings,
            next_id: NamespaceId::FIRST_DECLARED,
        }
    }

    /// Returns how many bindings are in scope. [`Self::close`] takes it back as the scope to
    /// return to.
    pub(crate) const fn len(&self) -> usize {
        self.bindings.len()
    }

    /// Ends every scope opened since [`Self::len`] was `outer`.
    pub(crate) fn close(&mut self, outer: usize) {
        self.bindings.truncate(outer);
    }

    /// Binds `prefix`, or the default namespace if it is empty, to the normalized value `name`.
    pub(crate) fn declare(&mut self, prefix: &str, name: &str) -> Result<(), XmlSafetyError> {
        if self.bindings.len() >= self.max_bindings {
            return Err(XmlSafetyError::TooManyNamespaces);
        }
        let known = self
            .bindings
            .iter()
            .find(|binding| same_name(binding.name.as_bytes(), name.as_bytes()));
        let id = if let Some(known) = known {
            known.id
        } else {
            self.next_id += 1;
            NamespaceId(self.next_id - 1)
        };
        self.bindings.push(Binding {
            prefix: prefix.to_owned(),
            name: name.to_owned(),
            id,
        });
        Ok(())
    }

    /// Returns the namespace bound to `prefix`, or the default namespace for an empty one.
    pub(crate) fn lookup(&self, prefix: &str) -> Option<(NamespaceId, &str)> {
        if prefix == "xml" {
            return Some((NamespaceId::XML, XML_NAMESPACE_URI));
        }
        self.bindings
            .iter()
            .rev()
            .find(|binding| same_name(binding.prefix.as_bytes(), prefix.as_bytes()))
            .filter(|binding| !binding.name.is_empty())
            .map(|binding| (binding.id, binding.name.as_str()))
    }

    /// Returns the namespace of an element called `name`, or `None` when it is in none.
    pub(crate) fn element_namespace(&self, name: &str) -> Result<Option<&str>, UnboundPrefix> {
        match split_qualified_name(name).0 {
            Some(prefix) => self.prefix_namespace(prefix),
            None => Ok(self.lookup("").map(|(_, namespace)| namespace)),
        }
    }

    /// Returns the namespace of an attribute called `name`. An attribute without a prefix is in
    /// none.
    pub(crate) fn attribute_namespace(&self, name: &str) -> Result<Option<&str>, UnboundPrefix> {
        match split_qualified_name(name).0 {
            Some("xmlns") => Ok(Some(XMLNS_NAMESPACE_URI)),
            Some(prefix) => self.prefix_namespace(prefix),
            None => Ok(None),
        }
    }

    fn prefix_namespace(&self, prefix: &str) -> Result<Option<&str>, UnboundPrefix> {
        let (_, namespace) = self.lookup(prefix).ok_or(UnboundPrefix)?;
        Ok(Some(namespace))
    }
}

/// Counts the bytes that [`same_name`] may compare, so that tests can check the work instead of
/// the time.
#[cfg(test)]
pub(crate) mod work {
    use std::cell::Cell;

    thread_local! {
        static BYTES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn add(bytes: usize) {
        BYTES.set(BYTES.get() + bytes);
    }

    /// Returns the bytes compared while `run` runs.
    pub(crate) fn of(run: impl FnOnce()) -> usize {
        let before = BYTES.get();
        run();
        BYTES.get() - before
    }
}

#[cfg(test)]
mod tests;
