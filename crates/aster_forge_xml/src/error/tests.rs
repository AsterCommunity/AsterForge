//! `Display`, `Debug` and sources of the XML errors.

use super::*;

#[test]
fn wrapped_errors_do_not_repeat_their_source() {
    let safety = XmlError::Safety(XmlSafetyError::TextTooLarge);
    assert_eq!(
        safety.to_string(),
        "XML text size exceeds the configured limit"
    );

    let io = XmlError::Io(std::io::Error::other("fixture failure"));
    assert_eq!(io.to_string(), "XML I/O failed");
    assert_eq!(
        std::error::Error::source(&io).map(ToString::to_string),
        Some("fixture failure".into())
    );
}

/// The parser's message quotes the document: it stays behind `raw()`.
#[test]
fn syntax_errors_keep_the_parser_message_out_of_display_and_debug() {
    let parser = quick_xml::Error::from(quick_xml::errors::IllFormedError::MismatchedEndTag {
        expected: "canary-open".into(),
        found: "canary-close".into(),
    });
    let error = XmlError::from(XmlSyntaxError::parser(parser));
    assert_eq!(
        error.to_string(),
        "invalid XML: the elements are not well-formed"
    );
    let debug = format!("{error:?}");
    assert!(!debug.contains("canary"), "{debug}");
    assert!(std::error::Error::source(&error).is_none());
    let XmlError::InvalidXml(syntax) = &error else {
        panic!("a syntax error: {error:?}");
    };
    assert_eq!(syntax.problem(), XmlSyntaxProblem::IllFormed);
    assert!(
        syntax
            .raw()
            .is_some_and(|raw| raw.to_string().contains("canary-open"))
    );
}

#[test]
fn data_problems_have_fixed_text() {
    assert_eq!(
        XmlError::from(XmlDataProblem::DuplicateAttribute).to_string(),
        "invalid XML data: duplicate expanded attribute"
    );
}

/// A binding problem reads the same from a reader and the writer, with fixed text.
#[test]
fn namespace_binding_problems_have_fixed_text() {
    let problem = XmlNamespaceBindingProblem::PrefixUndeclared;
    assert_eq!(
        XmlError::from(XmlSyntaxError::new(XmlSyntaxProblem::NamespaceBinding(
            problem
        )))
        .to_string(),
        "invalid XML: a prefix is undeclared"
    );
    assert_eq!(
        XmlError::from(XmlDataProblem::InvalidNamespaceBinding(problem)).to_string(),
        "invalid XML data: invalid namespace binding: a prefix is undeclared"
    );
}

/// quick-xml's four resolver verdicts map to the problems the shared rule returns, and keep the
/// raw error (which quotes the document) out of `Display`.
#[test]
fn quick_xml_binding_errors_map_to_the_shared_problems() {
    for (error, expected) in [
        (
            NamespaceError::InvalidXmlnsPrefixBind("canary".into()),
            XmlNamespaceBindingProblem::XmlnsPrefixDeclared,
        ),
        (
            NamespaceError::InvalidXmlPrefixBind("canary".into()),
            XmlNamespaceBindingProblem::XmlPrefixRebound,
        ),
        (
            NamespaceError::InvalidPrefixForXml("canary".into()),
            XmlNamespaceBindingProblem::XmlNamespaceBound,
        ),
        (
            NamespaceError::InvalidPrefixForXmlns("canary".into()),
            XmlNamespaceBindingProblem::XmlnsNamespaceBound,
        ),
    ] {
        let syntax = XmlSyntaxError::parser(error);
        assert_eq!(
            syntax.problem(),
            XmlSyntaxProblem::NamespaceBinding(expected)
        );
        assert!(syntax.raw().is_some());
        assert!(!syntax.to_string().contains("canary"), "{syntax}");
    }
    assert_eq!(
        XmlSyntaxError::parser(NamespaceError::UnknownPrefix("canary".into())).problem(),
        XmlSyntaxProblem::Namespace
    );
}
