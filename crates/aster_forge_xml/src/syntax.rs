//! Shared XML syntax and parser error classification.

use std::borrow::Cow;

use quick_xml::events::{BytesRef, BytesStart};
use quick_xml::reader::Config;

use crate::{
    XmlDataProblem, XmlError, XmlNamespaceBindingProblem, XmlSafetyError, XmlSyntaxError,
    XmlSyntaxProblem,
};

/// The namespace of the `xml` prefix, which needs no declaration and which no other prefix can have
/// (Namespaces in XML 1.0 §3).
pub const XML_NAMESPACE_URI: &str = "http://www.w3.org/XML/1998/namespace";
pub(crate) const XMLNS_NAMESPACE_URI: &str = "http://www.w3.org/2000/xmlns/";

/// Splits a Namespaces in XML 1.0 §4 `QName` into its optional prefix and its local part, or
/// returns `None` when `name` is not one.
///
/// §4: `QName ::= PrefixedName | UnprefixedName`, `PrefixedName ::= Prefix ':' LocalPart`,
/// `UnprefixedName ::= LocalPart`, with `Prefix` and `LocalPart` both `NCName`. Every reader and
/// the writer use this one rule for element and attribute names; each maps `None` to its own
/// error.
pub(crate) fn qualified_name_parts(name: &str) -> Option<(Option<&str>, &str)> {
    let (prefix, local) = split_qualified_name(name);
    (is_valid_xml_local_name(local) && prefix.is_none_or(is_valid_xml_local_name))
        .then_some((prefix, local))
}

pub(crate) fn split_qualified_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((prefix, local)) => (Some(prefix), local),
        None => (None, name),
    }
}

/// Returns whether `value` consists of XML white space only, which is what XML 1.0 §2.3 calls
/// `S`: space, tab, carriage return and line feed. An empty `value` is white space too.
///
/// Other Unicode white space, such as U+00A0, is character data.
#[must_use]
pub fn is_xml_whitespace(value: &str) -> bool {
    value.bytes().all(is_xml_whitespace_byte)
}

/// Removes leading and trailing XML white space (`S`, XML 1.0 §2.3).
pub(crate) fn trim_xml_whitespace(value: &str) -> &str {
    value.trim_matches(|character: char| u8::try_from(character).is_ok_and(is_xml_whitespace_byte))
}

const fn is_xml_whitespace_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

/// Returns the prefix that an attribute named `name` declares (`""` for `xmlns`), or `None` when it
/// is no namespace declaration.
pub(crate) fn namespace_declaration_prefix(name: &str) -> Option<&str> {
    if name == "xmlns" {
        Some("")
    } else {
        name.strip_prefix("xmlns:")
    }
}

/// Returns whether XML 1.0 §2.2 `Char` allows `character`: tab, line feed, carriage return, and
/// everything from U+0020 except U+FFFE and U+FFFF. No reference can express another character.
#[must_use]
pub const fn is_xml_char(character: char) -> bool {
    matches!(
        character,
        '\u{9}' | '\u{A}' | '\u{D}'
            | '\u{20}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

/// Checks that `value` has only characters that [`is_xml_char`] allows.
pub(crate) fn validate_xml_text(value: &str) -> Result<(), XmlError> {
    if value.chars().all(is_xml_char) {
        Ok(())
    } else {
        Err(XmlDataProblem::ForbiddenCharacter.into())
    }
}

/// XML 1.0 §2.4: "The right angle bracket (>) [...] MUST, for compatibility, be escaped [...] when
/// it appears in the string " ]]> " in content, when that string is not marking the end of a CDATA
/// section." quick-xml does not check it. A reference ends a text event, so `raw` holds the whole
/// string if it appears.
pub(crate) fn check_character_data(raw: &str) -> Result<(), XmlError> {
    if raw.contains("]]>") {
        Err(XmlSyntaxError::new(XmlSyntaxProblem::CdataEndInText).into())
    } else {
        Ok(())
    }
}

/// XML 1.0 §3.1 `STag ::= '<' Name (S Attribute)* S? '>'`: white space comes before every
/// attribute; and Well-formedness constraint No < in Attribute Values: "The replacement text of any
/// entity referred to directly or indirectly in an attribute value MUST NOT contain a <", nor does
/// `AttValue` itself. quick-xml checks neither.
pub(crate) fn check_attribute_text(start: &BytesStart<'_>) -> Result<(), XmlError> {
    let mut quote = None;
    let mut after_value = false;
    for byte in start.attributes_raw().bytes() {
        let valid = if let Some(open) = quote {
            if byte == open {
                quote = None;
                after_value = true;
            }
            byte != b'<'
        } else {
            let separated = !after_value || is_xml_whitespace_byte(byte);
            after_value = false;
            if matches!(byte, b'"' | b'\'') {
                quote = Some(byte);
            }
            separated
        };
        if !valid {
            return Err(XmlSyntaxError::new(XmlSyntaxProblem::Attribute).into());
        }
    }
    Ok(())
}

/// Resolves a character reference or one of the five predefined entities.
pub(crate) fn decode_reference(reference: &BytesRef<'_>) -> Result<Cow<'static, str>, XmlError> {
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

/// Returns whether `name` is one XML Namespaces `NCName` local name.
///
/// This validates the XML 1.0 name character ranges while excluding `:`, which separates a
/// lexical prefix from its local name.
#[must_use]
pub fn is_valid_xml_local_name(name: &str) -> bool {
    // Namespaces in XML 1.0 §3: `NCName ::= Name - (Char* ':' Char*)`, "An XML Name, minus the
    // ':'". `is_name_start` excludes `:`, so `NameStartChar (NameChar)*` without it is an NCName.
    let mut characters = name.chars();
    characters.next().is_some_and(is_name_start) && characters.all(is_name_char)
}

/// XML 1.0 (Fifth Edition) §2.3 `[4] NameStartChar ::= ":" | [A-Z] | "_" | [a-z] | [#xC0-#xD6] |
/// [#xD8-#xF6] | [#xF8-#x2FF] | [#x370-#x37D] | [#x37F-#x1FFF] | [#x200C-#x200D] |
/// [#x2070-#x218F] | [#x2C00-#x2FEF] | [#x3001-#xD7FF] | [#xF900-#xFDCF] | [#xFDF0-#xFFFD] |
/// [#x10000-#xEFFFF]`, without `":"`, which an `NCName` excludes.
pub(crate) fn is_name_start(character: char) -> bool {
    matches!(
        character,
        'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{00C0}'..='\u{00D6}'
            | '\u{00D8}'..='\u{00F6}'
            | '\u{00F8}'..='\u{02FF}'
            | '\u{0370}'..='\u{037D}'
            | '\u{037F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

/// XML 1.0 (Fifth Edition) §2.3 `[4a] NameChar ::= NameStartChar | "-" | "." | [0-9] | #xB7 |
/// [#x0300-#x036F] | [#x203F-#x2040]`, again without `":"`.
pub(crate) fn is_name_char(character: char) -> bool {
    is_name_start(character)
        || character.is_ascii_digit()
        || matches!(character, '-' | '.' | '\u{B7}')
        || ('\u{300}'..='\u{36F}').contains(&character)
        || ('\u{203F}'..='\u{2040}').contains(&character)
}

/// Checks one namespace declaration: `xmlns="uri"` (`prefix` is empty) or `xmlns:prefix="uri"`,
/// with `uri` the attribute's normalized value.
///
/// Every reader and the writer call this one rule for every declaration; each maps the problem to
/// its own error. The checks run in the order of [`XmlNamespaceBindingProblem`]'s variants.
pub(crate) fn check_namespace_binding(
    prefix: &str,
    uri: &str,
) -> Result<(), XmlNamespaceBindingProblem> {
    // Namespaces in XML 1.0 §3, Namespace constraint: Reserved Prefixes and Namespace Names:
    // "The prefix xml is by definition bound to the namespace name
    // http://www.w3.org/XML/1998/namespace. It MAY, but need not, be declared, and MUST NOT be
    // bound to any other namespace name. Other prefixes MUST NOT be bound to this namespace name,
    // and it MUST NOT be declared as the default namespace. The prefix xmlns is used only to
    // declare namespace bindings and is by definition bound to the namespace name
    // http://www.w3.org/2000/xmlns/. It MUST NOT be declared. Other prefixes MUST NOT be bound to
    // this namespace name, and it MUST NOT be declared as the default namespace."
    if prefix == "xmlns" {
        return Err(XmlNamespaceBindingProblem::XmlnsPrefixDeclared);
    }
    if prefix == "xml" {
        return if uri == XML_NAMESPACE_URI {
            Ok(())
        } else {
            Err(XmlNamespaceBindingProblem::XmlPrefixRebound)
        };
    }
    if uri == XML_NAMESPACE_URI {
        return Err(XmlNamespaceBindingProblem::XmlNamespaceBound);
    }
    if uri == XMLNS_NAMESPACE_URI {
        return Err(XmlNamespaceBindingProblem::XmlnsNamespaceBound);
    }
    // Namespaces in XML 1.0 §5, Namespace constraint: No Prefix Undeclaring: "In a namespace
    // declaration for a prefix (i.e., where the NSAttName is a PrefixedAttName), the attribute
    // value MUST NOT be empty." §6.2 keeps the default one: "The attribute value in a default
    // namespace declaration MAY be empty."
    if !prefix.is_empty() && uri.is_empty() {
        return Err(XmlNamespaceBindingProblem::PrefixUndeclared);
    }
    // Namespaces in XML 1.0 §3: "The attribute's normalized value MUST be either a URI reference
    // — the namespace name identifying the namespace — or an empty string." (§2.2: "The empty
    // string, though it is a legal URI reference, cannot be used as a namespace name.")
    if !is_valid_xml_namespace_name(uri) {
        return Err(XmlNamespaceBindingProblem::InvalidNamespaceName);
    }
    Ok(())
}

/// Returns whether a namespace name is a lexically valid URI reference.
///
/// The empty value is retained for the XML Namespaces default-namespace undeclaration. Callers
/// whose protocol requires a concrete namespace must reject it separately.
#[must_use]
pub fn is_valid_xml_namespace_name(uri: &str) -> bool {
    if uri.chars().any(|character| {
        character.is_control()
            || character.is_whitespace()
            || matches!(
                character,
                '<' | '>' | '"' | '{' | '}' | '|' | '\\' | '^' | '`'
            )
    }) {
        return false;
    }

    let mut bytes = uri.as_bytes().iter();
    while let Some(byte) = bytes.next() {
        if *byte != b'%' {
            continue;
        }
        let (Some(first), Some(second)) = (bytes.next(), bytes.next()) else {
            return false;
        };
        if !first.is_ascii_hexdigit() || !second.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Applies the reader checks every parser in this crate enables.
pub(crate) fn configure_reader(config: &mut Config) {
    config.trim_text(false);
    // XML 1.0 §2.5 `Comment`: a comment contains no `--` and does not end with `-`. quick-xml
    // checks this only on request.
    config.check_comments = true;
}

/// XML 1.0 §2.1 `document ::= prolog element Misc*`, with §2.8 `Misc ::= Comment | PI | S` and
/// §2.3 `S ::= (#x20 | #x9 | #xD | #xA)+`: outside the root element the only character data is
/// literal whitespace. `char::is_whitespace` is wider than `S` and must not be used here.
pub(crate) fn check_text_outside_root(raw: &str) -> Result<(), XmlError> {
    if is_xml_whitespace(raw) {
        Ok(())
    } else {
        Err(content_outside_root())
    }
}

/// XML 1.0 §2.1 and §2.8 `Misc`: CDATA and references never appear outside the root element.
pub(crate) fn content_outside_root() -> XmlError {
    XmlSyntaxError::new(XmlSyntaxProblem::ContentOutsideRoot).into()
}

/// Namespaces in XML 1.0 §7: "element and attribute names MUST match the production for
/// `QName`" ([`qualified_name_parts`]).
pub(crate) fn invalid_name() -> XmlError {
    XmlSyntaxError::new(XmlSyntaxProblem::InvalidName).into()
}

/// Namespaces in XML 1.0 §5, Namespace constraint: Prefix Declared (on `STag`, `ETag`,
/// `EmptyElemTag` and `Attribute`): "The namespace prefix, unless it is xml or xmlns, MUST have
/// been declared in a namespace declaration attribute in either the start-tag of the element where
/// the prefix is used or in an ancestor element (i.e., an element in whose content the prefixed
/// markup occurs)." §3 adds "Element names MUST NOT have the prefix xmlns", so an element with
/// that prefix is reported the same way.
pub(crate) fn unbound_prefix() -> XmlError {
    XmlSyntaxError::new(XmlSyntaxProblem::UnboundPrefix).into()
}

/// The tag an element is read or written with: a start tag (`<a>`, closed by a later end tag) or
/// an empty-element tag (`<a/>`, XML 1.0 §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElementTag {
    Start,
    Empty,
}

/// XML 1.0 §2.8 `prolog ::= XMLDecl? Misc* (doctypedecl Misc*)?`: the XML declaration, if
/// present, is the first event of the document, so it appears at most once. `event_number`
/// counts the declaration itself, from 1.
pub(crate) fn check_declaration_is_first(event_number: usize) -> Result<(), XmlError> {
    if event_number == 1 {
        Ok(())
    } else {
        Err(XmlSyntaxError::new(XmlSyntaxProblem::MisplacedDeclaration).into())
    }
}

/// Namespaces in XML 1.0 §6.3: no element has two attributes with the same expanded name.
/// Attributes without a prefix are in no namespace, so they can only collide by qualified name,
/// which quick-xml already rejects (XML 1.0 §3.1 Unique Att Spec).
pub(crate) fn duplicate_attribute() -> XmlError {
    XmlSyntaxError::new(XmlSyntaxProblem::DuplicateAttribute).into()
}

pub(crate) fn map_quick_xml_error(error: quick_xml::Error) -> XmlError {
    match error {
        quick_xml::Error::Encoding(_) => XmlSafetyError::InvalidEncoding.into(),
        error @ (quick_xml::Error::Io(_)
        | quick_xml::Error::Syntax(_)
        | quick_xml::Error::IllFormed(_)
        | quick_xml::Error::InvalidAttr(_)
        | quick_xml::Error::Escape(_)
        | quick_xml::Error::Namespace(_)) => XmlSyntaxError::parser(error).into(),
    }
}

/// Returns the length of the byte order mark at the start of `source`. quick-xml drops the mark
/// without counting it, so this has to be added to every position it reports.
pub(crate) fn byte_order_mark_length(source: &[u8]) -> u64 {
    if source.starts_with("\u{feff}".as_bytes()) {
        3
    } else {
        0
    }
}

// External-entity classification relies on quick-xml reporting `InvalidBangMarkup` with
// `error_position()` at the opening `<!ENTITY`. The complete-document entry-point tests pin this
// contract so a quick-xml upgrade cannot silently downgrade the error to generic malformed XML.
pub(crate) fn map_quick_xml_error_at(
    error: quick_xml::Error,
    error_position: u64,
    input: &[u8],
) -> XmlError {
    if matches!(
        error,
        quick_xml::Error::Syntax(quick_xml::errors::SyntaxError::InvalidBangMarkup)
    ) && usize::try_from(error_position.saturating_add(byte_order_mark_length(input)))
        .ok()
        .and_then(|position| input.get(position..))
        .is_some_and(|input| input.starts_with(b"<!ENTITY"))
    {
        XmlSafetyError::ExternalEntity.into()
    } else {
        map_quick_xml_error(error)
    }
}
