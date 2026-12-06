//! Shared XML syntax and parser error classification.

use quick_xml::reader::Config;

use crate::{XmlError, XmlSafetyError, XmlSyntaxError, XmlSyntaxProblem};

pub(crate) const XML_NAMESPACE_URI: &str = "http://www.w3.org/XML/1998/namespace";
pub(crate) const XMLNS_NAMESPACE_URI: &str = "http://www.w3.org/2000/xmlns/";

pub(crate) fn validate_qualified_name(name: &str) -> Result<(Option<&str>, &str), XmlError> {
    let (prefix, local) = split_qualified_name(name);
    if !valid_name(local)
        || prefix.is_some_and(|prefix| !valid_name(prefix))
        || name.matches(':').count() > 1
    {
        return Err(XmlSafetyError::Malformed.into());
    }
    Ok((prefix, local))
}

pub(crate) fn split_qualified_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((prefix, local)) => (Some(prefix), local),
        None => (None, name),
    }
}

/// Returns whether `name` is one XML Namespaces `NCName` local name.
///
/// This validates the XML 1.0 name character ranges while excluding `:`, which separates a
/// lexical prefix from its local name.
#[must_use]
pub fn is_valid_xml_local_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters.next().is_some_and(is_name_start) && characters.all(is_name_char)
}

pub(crate) use is_valid_xml_local_name as valid_name;

fn is_name_start(character: char) -> bool {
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

fn is_name_char(character: char) -> bool {
    is_name_start(character)
        || character.is_ascii_digit()
        || matches!(character, '-' | '.' | '\u{B7}')
        || ('\u{300}'..='\u{36F}').contains(&character)
        || ('\u{203F}'..='\u{2040}').contains(&character)
}

pub(crate) fn validate_namespace_binding(prefix: &str, uri: &str) -> Result<(), XmlError> {
    if prefix == "xmlns"
        || uri == XMLNS_NAMESPACE_URI
        || (prefix == "xml" && uri != XML_NAMESPACE_URI)
        || (prefix != "xml" && uri == XML_NAMESPACE_URI)
        || (!prefix.is_empty() && uri.is_empty())
        || !is_valid_xml_namespace_name(uri)
    {
        Err(XmlSafetyError::Malformed.into())
    } else {
        Ok(())
    }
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
    if raw
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        Ok(())
    } else {
        Err(content_outside_root())
    }
}

/// XML 1.0 §2.1 and §2.8 `Misc`: CDATA and references never appear outside the root element.
pub(crate) fn content_outside_root() -> XmlError {
    XmlSyntaxError::new(XmlSyntaxProblem::ContentOutsideRoot).into()
}

/// XML 1.0 §2.8 `prolog ::= XMLDecl? Misc* (doctypedecl Misc*)?`: the XML declaration, if
/// present, is the first event of the document, so it appears at most once.
pub(crate) fn check_declaration_is_first(is_first_event: bool) -> Result<(), XmlError> {
    if is_first_event {
        Ok(())
    } else {
        Err(XmlSyntaxError::new(XmlSyntaxProblem::MisplacedDeclaration).into())
    }
}

/// Namespaces in XML 1.0 §6.3: no element has two attributes with the same expanded name.
///
/// `names` holds the `(namespace name, local name)` of each prefixed attribute, with the namespace
/// name after attribute-value normalization (Namespaces in XML 1.0 §2.3 compares those strings).
/// Unprefixed attributes are in no namespace, so they can only collide by qualified name, which
/// quick-xml already rejects (XML 1.0 §3.1 Unique Att Spec).
pub(crate) fn check_unique_expanded_names<N: Ord>(names: &mut [N]) -> Result<(), XmlError> {
    names.sort_unstable();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        Err(XmlSyntaxError::new(XmlSyntaxProblem::DuplicateAttribute).into())
    } else {
        Ok(())
    }
}

pub(crate) fn map_quick_xml_error(error: quick_xml::Error) -> XmlError {
    match error {
        quick_xml::Error::Namespace(quick_xml::name::NamespaceError::TooManyBindings(_)) => {
            XmlSafetyError::TooManyNamespaces.into()
        }
        quick_xml::Error::Encoding(_) => XmlSafetyError::InvalidEncoding.into(),
        error => XmlSyntaxError::parser(error).into(),
    }
}

// External-entity classification relies on quick-xml reporting `InvalidBangMarkup` with
// `error_position()` at the opening `<!ENTITY`. The complete-document entry-point tests pin this
// contract so a quick-xml upgrade cannot silently downgrade the error to generic malformed XML.
pub(crate) fn map_quick_xml_error_at(
    error: quick_xml::Error,
    error_position: usize,
    input: &[u8],
    reject_doctype: bool,
) -> XmlError {
    if reject_doctype
        && matches!(
            error,
            quick_xml::Error::Syntax(quick_xml::errors::SyntaxError::InvalidBangMarkup)
        )
        && input
            .get(error_position..)
            .is_some_and(|input| input.starts_with(b"<!ENTITY"))
    {
        XmlSafetyError::ExternalEntity.into()
    } else {
        map_quick_xml_error(error)
    }
}
