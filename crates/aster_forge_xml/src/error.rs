//! Error types for bounded XML parsing and source I/O.

use std::fmt;

use quick_xml::name::NamespaceError;

/// Failures produced while applying an [`XmlSafetyPolicy`](crate::XmlSafetyPolicy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmlSafetyError {
    /// One or more configured limits are zero.
    InvalidPolicy,
    /// The input is larger than the configured byte limit.
    InputTooLarge,
    /// Generated XML exceeds the configured byte limit.
    OutputTooLarge,
    /// The input declares a DTD or custom entity while declarations are prohibited.
    ExternalEntity,
    /// The element nesting depth exceeds the configured limit.
    TooDeep,
    /// The total element count exceeds the configured limit.
    TooManyElements,
    /// An element has more attributes than the configured limit.
    TooManyAttributes,
    /// Namespace declarations simultaneously in scope exceed the configured limit.
    TooManyNamespaces,
    /// The total decoded text and CDATA size exceeds the configured limit.
    TextTooLarge,
    /// The parser emitted more events than the configured limit.
    TooManyEvents,
    /// The document contains bytes that are not valid in its declared encoding.
    InvalidEncoding,
    /// The input is not one complete, well-formed, single-root XML document.
    Malformed,
}

impl fmt::Display for XmlSafetyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidPolicy => "XML safety limits must be positive",
            Self::InputTooLarge => "XML input exceeds the configured byte limit",
            Self::OutputTooLarge => "XML output exceeds the configured byte limit",
            Self::ExternalEntity => "XML DTD and custom entity declarations are not allowed",
            Self::TooDeep => "XML nesting depth exceeds the configured limit",
            Self::TooManyElements => "XML element count exceeds the configured limit",
            Self::TooManyNamespaces => "XML namespace bindings exceed the configured limit",
            Self::TooManyAttributes => "XML attribute count exceeds the configured limit",
            Self::TextTooLarge => "XML text size exceeds the configured limit",
            Self::TooManyEvents => "XML event count exceeds the configured limit",
            Self::InvalidEncoding => "XML input contains invalid encoded text",
            Self::Malformed => "malformed XML input",
        })
    }
}

impl std::error::Error for XmlSafetyError {}

/// Errors produced while parsing, retaining or writing an XML document.
///
/// `Display` is fixed text: it never shows the document's names, values or text (`WebDAV` clients
/// send them), and the parser's own message is only behind [`XmlSyntaxError::raw`].
#[derive(Debug, thiserror::Error)]
pub enum XmlError {
    /// A configured input safety boundary was crossed.
    #[error(transparent)]
    Safety(#[from] XmlSafetyError),
    /// The document is structurally invalid.
    #[error(transparent)]
    InvalidXml(XmlSyntaxError),
    /// A writer operation would produce invalid XML or violate writer or reader state.
    #[error("invalid XML data: {0}")]
    InvalidData(XmlDataProblem),
    /// Reading or writing failed.
    #[error("XML I/O failed")]
    Io(#[from] std::io::Error),
}

impl From<XmlSyntaxError> for XmlError {
    fn from(error: XmlSyntaxError) -> Self {
        Self::InvalidXml(error)
    }
}

impl From<XmlDataProblem> for XmlError {
    fn from(problem: XmlDataProblem) -> Self {
        Self::InvalidData(problem)
    }
}

/// A structurally invalid document: what is wrong, with the XML parser's error kept for
/// [`Self::raw`].
///
/// `Display` and `Debug` show only [`Self::problem`]; the error has no `source()`.
pub struct XmlSyntaxError {
    problem: XmlSyntaxProblem,
    raw: Option<quick_xml::Error>,
}

impl XmlSyntaxError {
    /// A problem found by this crate, without a parser error.
    pub(crate) const fn new(problem: XmlSyntaxProblem) -> Self {
        Self { problem, raw: None }
    }

    /// Classifies the XML parser's error by its variant.
    pub(crate) fn parser(error: impl Into<quick_xml::Error>) -> Self {
        let error = error.into();
        let problem = match &error {
            quick_xml::Error::Io(_) => XmlSyntaxProblem::Read,
            quick_xml::Error::Syntax(_) => XmlSyntaxProblem::Syntax,
            quick_xml::Error::IllFormed(
                quick_xml::errors::IllFormedError::DoubleHyphenInComment,
            ) => XmlSyntaxProblem::CommentDoubleHyphen,
            quick_xml::Error::IllFormed(_) => XmlSyntaxProblem::IllFormed,
            quick_xml::Error::InvalidAttr(
                quick_xml::events::attributes::AttrError::Duplicated(..),
            ) => XmlSyntaxProblem::DuplicateAttribute,
            quick_xml::Error::InvalidAttr(_) => XmlSyntaxProblem::Attribute,
            quick_xml::Error::Encoding(_) => XmlSyntaxProblem::Encoding,
            quick_xml::Error::Escape(_) => XmlSyntaxProblem::Reference,
            // quick-xml's resolver checks four of the binding rules before this crate sees the
            // declaration; its verdicts map to the same problems the shared rule returns.
            quick_xml::Error::Namespace(NamespaceError::InvalidXmlnsPrefixBind(_)) => {
                XmlSyntaxProblem::NamespaceBinding(XmlNamespaceBindingProblem::XmlnsPrefixDeclared)
            }
            quick_xml::Error::Namespace(NamespaceError::InvalidXmlPrefixBind(_)) => {
                XmlSyntaxProblem::NamespaceBinding(XmlNamespaceBindingProblem::XmlPrefixRebound)
            }
            quick_xml::Error::Namespace(NamespaceError::InvalidPrefixForXml(_)) => {
                XmlSyntaxProblem::NamespaceBinding(XmlNamespaceBindingProblem::XmlNamespaceBound)
            }
            quick_xml::Error::Namespace(NamespaceError::InvalidPrefixForXmlns(_)) => {
                XmlSyntaxProblem::NamespaceBinding(XmlNamespaceBindingProblem::XmlnsNamespaceBound)
            }
            quick_xml::Error::Namespace(_) => XmlSyntaxProblem::Namespace,
        };
        Self {
            problem,
            raw: Some(error),
        }
    }

    /// What is wrong.
    #[must_use]
    pub const fn problem(&self) -> XmlSyntaxProblem {
        self.problem
    }

    /// The XML parser's error, when it found the problem.
    ///
    /// **Never log it**, and never put it in a response: its message quotes names, entity
    /// references and text from the document.
    #[must_use]
    pub fn raw(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {
        self.raw
            .as_ref()
            .map(|error| error as &(dyn std::error::Error + Send + Sync + 'static))
    }
}

impl fmt::Display for XmlSyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid XML: {}", self.problem)
    }
}

impl fmt::Debug for XmlSyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XmlSyntaxError")
            .field("problem", &self.problem)
            .field("has_raw", &self.raw.is_some())
            .finish()
    }
}

impl std::error::Error for XmlSyntaxError {}

/// What is structurally wrong with a document ([`XmlSyntaxError::problem`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmlSyntaxProblem {
    /// The parser could not read the source.
    Read,
    /// The document does not follow the XML grammar.
    Syntax,
    /// The elements are not well-formed (a missing or mismatched end tag).
    IllFormed,
    /// An attribute is malformed.
    Attribute,
    /// Two attributes of one element have the same expanded name (XML 1.0 §3.1 Unique Att Spec,
    /// Namespaces in XML 1.0 §6.3), including two prefixes bound to one namespace name.
    DuplicateAttribute,
    /// Text, CDATA or a reference appears before or after the root element, where XML 1.0 §2.1
    /// allows only comments, processing instructions and whitespace (`Misc`).
    ContentOutsideRoot,
    /// An XML declaration is not the first thing in the document, or appears twice (XML 1.0
    /// §2.8 `prolog`).
    MisplacedDeclaration,
    /// A comment contains `--` or ends with `-` (XML 1.0 §2.5 `Comment`).
    CommentDoubleHyphen,
    /// Text is not valid in the document's encoding.
    Encoding,
    /// A character or entity reference is invalid.
    Reference,
    /// A namespace declaration is invalid in a way [`Self::NamespaceBinding`] does not name.
    Namespace,
    /// A namespace declaration breaks a binding rule of Namespaces in XML 1.0.
    NamespaceBinding(XmlNamespaceBindingProblem),
    /// A prefix has no namespace binding.
    UnknownPrefix {
        /// Whose prefix: `element namespace` or `attribute namespace`.
        of: &'static str,
    },
    /// An element appears where only text is allowed.
    NestedElement,
    /// More items than the document arena can index.
    TooMany {
        /// What there are too many of (`namespace scopes`, `XML attributes`).
        what: &'static str,
    },
    /// A borrowed value lies outside the XML source.
    OutsideSource,
}

impl fmt::Display for XmlSyntaxProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read => f.write_str("the source could not be read"),
            Self::Syntax => f.write_str("the document does not follow the XML grammar"),
            Self::IllFormed => f.write_str("the elements are not well-formed"),
            Self::Attribute => f.write_str("an attribute is malformed"),
            Self::DuplicateAttribute => f.write_str("two attributes have the same expanded name"),
            Self::ContentOutsideRoot => {
                f.write_str("character data appears outside the root element")
            }
            Self::MisplacedDeclaration => {
                f.write_str("the XML declaration is not at the start of the document")
            }
            Self::CommentDoubleHyphen => f.write_str("a comment contains `--` or ends with `-`"),
            Self::Encoding => f.write_str("text is not valid in the document encoding"),
            Self::Reference => f.write_str("a character or entity reference is invalid"),
            Self::Namespace => f.write_str("a namespace declaration is invalid"),
            Self::NamespaceBinding(problem) => write!(f, "{problem}"),
            Self::UnknownPrefix { of } => write!(f, "the {of} prefix has no binding"),
            Self::NestedElement => f.write_str("an element appears where only text is allowed"),
            Self::TooMany { what } => write!(f, "too many {what}"),
            Self::OutsideSource => f.write_str("a value lies outside the XML source"),
        }
    }
}

/// Which binding rule of Namespaces in XML 1.0 (Third Edition) a namespace declaration breaks.
///
/// The readers report it as [`XmlSyntaxProblem::NamespaceBinding`], the writer as
/// [`XmlDataProblem::InvalidNamespaceBinding`]. When one declaration breaks several rules, the
/// first variant listed here is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmlNamespaceBindingProblem {
    /// The `xmlns` prefix is declared (`xmlns:xmlns="..."`), whatever the value (§3, "It MUST NOT
    /// be declared").
    XmlnsPrefixDeclared,
    /// The `xml` prefix is bound to a namespace name other than
    /// `http://www.w3.org/XML/1998/namespace`, or undeclared (§3).
    XmlPrefixRebound,
    /// `http://www.w3.org/XML/1998/namespace` is bound to a prefix other than `xml`, or declared as
    /// the default namespace (§3).
    XmlNamespaceBound,
    /// `http://www.w3.org/2000/xmlns/` is bound to a prefix or declared as the default namespace
    /// (§3).
    XmlnsNamespaceBound,
    /// A prefix other than the default is undeclared with an empty value (§5, No Prefix
    /// Undeclaring). `xmlns=""` stays legal (§6.2).
    PrefixUndeclared,
    /// The value is not a URI reference (§3): it has a space, a control character, one of
    /// `<>"{}|\^` and backquote, or a `%` not followed by two hex digits.
    InvalidNamespaceName,
}

impl fmt::Display for XmlNamespaceBindingProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::XmlnsPrefixDeclared => "the `xmlns` prefix is declared",
            Self::XmlPrefixRebound => "the `xml` prefix is bound to another namespace name",
            Self::XmlNamespaceBound => {
                "the `xml` namespace name is bound to another prefix or as the default namespace"
            }
            Self::XmlnsNamespaceBound => {
                "the `xmlns` namespace name is bound to a prefix or as the default namespace"
            }
            Self::PrefixUndeclared => "a prefix is undeclared",
            Self::InvalidNamespaceName => "the namespace name is not a URI reference",
        })
    }
}

/// Why a writer or reader operation was refused ([`XmlError::InvalidData`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmlDataProblem {
    /// `end_element` without an open element.
    NoOpenElement,
    /// Text outside the root element.
    TextOutsideRoot,
    /// CDATA outside the root element.
    CdataOutsideRoot,
    /// CDATA containing `]]>`.
    CdataTerminator,
    /// A comment containing `--` or ending with `-`.
    CommentHyphens,
    /// A processing instruction targeting `xml`.
    ReservedProcessingInstruction,
    /// A processing instruction containing `?>`.
    ProcessingInstructionTerminator,
    /// A validated subtree written without an open parent element.
    SubtreeWithoutParent,
    /// An unprefixed validated subtree element would inherit the writer's default namespace.
    SubtreeInheritsDefaultNamespace,
    /// The document has unclosed elements.
    UnclosedElements,
    /// The document has no complete root element.
    NoRoot,
    /// The document would have more than one root element.
    MultipleRoots,
    /// A validated subtree has a malformed attribute.
    InvalidAttribute,
    /// Two attributes have the same expanded name.
    DuplicateAttribute,
    /// An element prefix has no namespace binding.
    UnboundElementPrefix,
    /// An attribute prefix has no namespace binding.
    UnboundAttributePrefix,
    /// A namespace declaration breaks a binding rule of Namespaces in XML 1.0.
    InvalidNamespaceBinding(XmlNamespaceBindingProblem),
    /// Two bindings of one prefix conflict.
    ConflictingNamespaceBinding,
    /// Two default namespace bindings conflict.
    ConflictingDefaultNamespace,
    /// A name is not an XML name.
    InvalidName,
    /// A value contains a character XML 1.0 forbids.
    ForbiddenCharacter,
    /// A status code is not a valid HTTP status.
    InvalidStatusCode,
    /// The stream reader's start buffer is incomplete.
    IncompleteStartBuffer,
    /// The operation needs the most recently read event to be a start tag.
    NotAtStart,
}

impl fmt::Display for XmlDataProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::NoOpenElement => "end_element called without an open element",
            Self::TextOutsideRoot => "text cannot appear outside the root",
            Self::CdataOutsideRoot => "CDATA cannot appear outside the root",
            Self::CdataTerminator => "CDATA contains `]]>`",
            Self::CommentHyphens => "comment contains an XML-forbidden hyphen sequence",
            Self::ReservedProcessingInstruction => "processing-instruction target cannot be `xml`",
            Self::ProcessingInstructionTerminator => "processing instruction contains `?>`",
            Self::SubtreeWithoutParent => "validated subtree requires an open parent element",
            Self::SubtreeInheritsDefaultNamespace => {
                "unprefixed validated subtree element would inherit the writer default namespace"
            }
            Self::UnclosedElements => "XML document has unclosed elements",
            Self::NoRoot => "XML document has no complete root",
            Self::MultipleRoots => "XML document cannot contain multiple roots",
            Self::InvalidAttribute => "validated subtree has a malformed attribute",
            Self::DuplicateAttribute => "duplicate expanded attribute",
            Self::UnboundElementPrefix => "element prefix has no namespace binding",
            Self::UnboundAttributePrefix => "attribute prefix has no namespace binding",
            Self::InvalidNamespaceBinding(problem) => {
                return write!(f, "invalid namespace binding: {problem}");
            }
            Self::ConflictingNamespaceBinding => "conflicting XML namespace binding",
            Self::ConflictingDefaultNamespace => "conflicting XML default namespace binding",
            Self::InvalidName => "invalid XML name",
            Self::ForbiddenCharacter => "value contains a character forbidden by XML 1.0",
            Self::InvalidStatusCode => "invalid HTTP status code",
            Self::IncompleteStartBuffer => "stream start buffer is incomplete",
            Self::NotAtStart => "operation requires the most recently read event to be Start",
        };
        f.write_str(text)
    }
}

#[cfg(test)]
mod tests;
