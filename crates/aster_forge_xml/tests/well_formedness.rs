//! Well-formedness rules of XML 1.0 (Fifth Edition) and Namespaces in XML 1.0 that every
//! complete-document entry point enforces: the event scanner, the arena DOM and the stream reader.
use std::io::{BufReader, Cursor};

use aster_forge_xml::{
    BorrowedDocument, OwnedDocument, XmlDataProblem, XmlError, XmlNamespaceBindingProblem,
    XmlSafetyError, XmlSafetyPolicy, XmlStreamEvent, XmlStreamReader, XmlStreamWriter,
    XmlSyntaxProblem, validate_xml_input,
};

fn stream(input: &[u8]) -> Result<(), XmlError> {
    let mut reader = XmlStreamReader::new(BufReader::new(input), XmlSafetyPolicy::untrusted())?;
    while !matches!(reader.read_event()?, XmlStreamEvent::Eof) {}
    Ok(())
}

fn problem(entry_point: &str, input: &[u8], result: Result<(), XmlError>) -> XmlSyntaxProblem {
    match result {
        Err(XmlError::InvalidXml(error)) => error.problem(),
        other => panic!(
            "{entry_point} must reject {:?} as invalid XML, got {other:?}",
            String::from_utf8_lossy(input)
        ),
    }
}

/// Every entry point rejects `input` with `expected`; the scanner, which reports only safety
/// classes, reports it as malformed.
fn assert_rejected(input: &[u8], expected: XmlSyntaxProblem) {
    assert_eq!(
        validate_xml_input(input, XmlSafetyPolicy::untrusted()),
        Err(XmlSafetyError::Malformed),
        "scanner: {:?}",
        String::from_utf8_lossy(input)
    );
    assert_eq!(
        problem(
            "BorrowedDocument",
            input,
            BorrowedDocument::parse(input).map(|_| ())
        ),
        expected
    );
    assert_eq!(
        problem(
            "OwnedDocument",
            input,
            OwnedDocument::from_reader(Cursor::new(input)).map(|_| ())
        ),
        expected
    );
    assert_eq!(problem("XmlStreamReader", input, stream(input)), expected);
}

fn assert_accepted(input: &[u8]) {
    let shown = String::from_utf8_lossy(input);
    validate_xml_input(input, XmlSafetyPolicy::untrusted())
        .unwrap_or_else(|error| panic!("scanner rejected {shown:?}: {error:?}"));
    BorrowedDocument::parse(input)
        .unwrap_or_else(|error| panic!("BorrowedDocument rejected {shown:?}: {error:?}"));
    OwnedDocument::from_reader(Cursor::new(input))
        .unwrap_or_else(|error| panic!("OwnedDocument rejected {shown:?}: {error:?}"));
    stream(input).unwrap_or_else(|error| panic!("XmlStreamReader rejected {shown:?}: {error:?}"));
}

/// Namespaces in XML 1.0 §6.3: no element may have two attributes with the same expanded name,
/// even when two different prefixes are bound to one namespace name.
#[test]
fn namespaces_6_3_rejects_two_attributes_with_one_expanded_name() {
    for input in [
        br#"<r xmlns:a="urn:x" xmlns:b="urn:x" a:id="1" b:id="2"/>"#.as_slice(),
        br#"<r xmlns:a="urn:x"><c xmlns:b="urn:x" a:id="1" b:id="2"/></r>"#,
        br#"<r xmlns:a="urn:x" xmlns:b="urn:x"><c a:id="1" b:id="2"></c></r>"#,
        // Namespace names compare after attribute-value normalization (§2.3).
        br#"<r xmlns:a="urn:x" xmlns:b="urn&#58;x" a:id="1" b:id="2"/>"#,
        // XML 1.0 §3.1 Unique Att Spec: the same qualified name twice.
        br#"<r id="1" id="2"/>"#,
        br#"<r xmlns:a="urn:x" a:id="1" a:id="2"/>"#,
    ] {
        assert_rejected(input, XmlSyntaxProblem::DuplicateAttribute);
    }
}

/// The §6.3 examples that stay legal: distinct namespaces, and an unprefixed attribute, which is
/// in no namespace even under a default namespace with the same URI as a prefix.
#[test]
fn namespaces_6_3_accepts_attributes_with_distinct_expanded_names() {
    for input in [
        br#"<r xmlns:a="urn:x" xmlns:b="urn:y" a:id="1" b:id="2" id="3"/>"#.as_slice(),
        br#"<r xmlns="urn:x" xmlns:a="urn:x" id="1" a:id="2"/>"#,
        br#"<r xmlns:a="urn:x"><c xmlns:a="urn:y" a:id="1"/><c a:id="2"/></r>"#,
        br#"<r xml:lang="en" lang="en"/>"#,
    ] {
        assert_accepted(input);
    }
}

/// XML 1.0 §2.1 `document ::= prolog element Misc*` and §2.8 `Misc ::= Comment | PI | S`: only
/// comments, processing instructions and the four `S` characters may appear outside the root.
#[test]
fn xml_2_1_rejects_character_data_outside_the_root() {
    for input in [
        b"<a/><![CDATA[ ]]>".as_slice(),
        b"<a/><![CDATA[x]]>",
        b"<![CDATA[ ]]><a/>",
        b"<a/>&#32;",
        b"<a/>&#x20;",
        b"&#10;<a/>",
        b"<a/>&amp;",
        b"<a/>garbage",
        "<a/>\u{2003}".as_bytes(),
        "\u{a0}<a/>".as_bytes(),
        "<a/>\u{85}".as_bytes(),
    ] {
        assert_rejected(input, XmlSyntaxProblem::ContentOutsideRoot);
    }
}

#[test]
fn xml_2_1_accepts_misc_outside_the_root() {
    assert_accepted(b" \t\r\n<!--c--><?pi x?>\n<a/> \t\r\n<!--c--><?pi?>\n");
}

/// XML 1.0 §2.8 `prolog ::= XMLDecl? Misc* (doctypedecl Misc*)?`: at most one XML declaration,
/// and only at the very start of the document (after an optional byte order mark).
#[test]
fn xml_2_8_rejects_a_declaration_that_is_not_first() {
    for input in [
        br#"<?xml version="1.0"?><?xml version="1.0"?><a/>"#.as_slice(),
        br#" <?xml version="1.0"?><a/>"#,
        br#"<!--c--><?xml version="1.0"?><a/>"#,
        br#"<?pi?><?xml version="1.0"?><a/>"#,
        br#"<a><?xml version="1.0"?></a>"#,
        br#"<a/><?xml version="1.0"?>"#,
    ] {
        assert_rejected(input, XmlSyntaxProblem::MisplacedDeclaration);
    }
}

#[test]
fn xml_2_8_accepts_one_leading_declaration() {
    assert_accepted(
        br#"<?xml version="1.0" encoding="utf-8"?>
<a/>"#,
    );
    assert_accepted("\u{feff}<?xml version=\"1.0\"?><a/>".as_bytes());
}

/// XML 1.0 §2.5 `Comment ::= '<!--' ((Char - '-') | ('-' (Char - '-')))* '-->'`: a comment
/// contains no `--` and does not end with `-`.
#[test]
fn xml_2_5_rejects_double_hyphen_in_comments() {
    for input in [
        b"<a><!-- x -- y --></a>".as_slice(),
        b"<!-- x -- --><a/>",
        b"<a/><!-- x --->",
        b"<a><!-----></a>",
    ] {
        assert_rejected(input, XmlSyntaxProblem::CommentDoubleHyphen);
    }
}

#[test]
fn xml_2_5_accepts_comments_with_single_hyphens() {
    assert_accepted(b"<a><!-- a - b --><!----><!---x--></a>");
}

const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

/// One namespace declaration that breaks a binding rule: the attribute name, its value as written
/// in the source, the same value after attribute-value normalization (what the writer is given),
/// and the problem every path reports.
struct BindingCase {
    declaration: &'static str,
    source: &'static str,
    value: &'static str,
    problem: XmlNamespaceBindingProblem,
}

const fn case(
    declaration: &'static str,
    source: &'static str,
    value: &'static str,
    problem: XmlNamespaceBindingProblem,
) -> BindingCase {
    BindingCase {
        declaration,
        source,
        value,
        problem,
    }
}

/// Namespaces in XML 1.0 §3 (Reserved Prefixes and Namespace Names; the value is a URI reference)
/// and §5 (No Prefix Undeclaring), one row per way of breaking each rule. quick-xml's resolver
/// already rejects the `xmlns:xmlns`, `xmlns:xml` and prefixed reserved-namespace rows on their raw
/// value; the stream reader used to accept every other row.
const BINDING_CASES: &[BindingCase] = {
    use XmlNamespaceBindingProblem::{
        InvalidNamespaceName, PrefixUndeclared, XmlNamespaceBound, XmlPrefixRebound,
        XmlnsNamespaceBound, XmlnsPrefixDeclared,
    };
    &[
        // "The prefix xmlns ... MUST NOT be declared", not even to its own namespace name.
        case("xmlns:xmlns", "urn:x", "urn:x", XmlnsPrefixDeclared),
        case(
            "xmlns:xmlns",
            XMLNS_NAMESPACE,
            XMLNS_NAMESPACE,
            XmlnsPrefixDeclared,
        ),
        case("xmlns:xmlns", "", "", XmlnsPrefixDeclared),
        // `xml` "MUST NOT be bound to any other namespace name".
        case("xmlns:xml", "urn:x", "urn:x", XmlPrefixRebound),
        case("xmlns:xml", "", "", XmlPrefixRebound),
        case(
            "xmlns:xml",
            XMLNS_NAMESPACE,
            XMLNS_NAMESPACE,
            XmlPrefixRebound,
        ),
        // "Other prefixes MUST NOT be bound to this namespace name, and it MUST NOT be declared
        // as the default namespace."
        case("xmlns:p", XML_NAMESPACE, XML_NAMESPACE, XmlNamespaceBound),
        case("xmlns", XML_NAMESPACE, XML_NAMESPACE, XmlNamespaceBound),
        // The rule compares the normalized value; quick-xml compares the raw one and misses it.
        case(
            "xmlns:p",
            "http://www.w3.org/XML/1998/namespac&#x65;",
            XML_NAMESPACE,
            XmlNamespaceBound,
        ),
        case(
            "xmlns:p",
            XMLNS_NAMESPACE,
            XMLNS_NAMESPACE,
            XmlnsNamespaceBound,
        ),
        case(
            "xmlns",
            XMLNS_NAMESPACE,
            XMLNS_NAMESPACE,
            XmlnsNamespaceBound,
        ),
        case(
            "xmlns",
            "http://www.w3.org/2000/xmlns&#x2F;",
            XMLNS_NAMESPACE,
            XmlnsNamespaceBound,
        ),
        // §5: "the attribute value MUST NOT be empty" for a prefixed declaration.
        case("xmlns:p", "", "", PrefixUndeclared),
        // §3: "The attribute's normalized value MUST be either a URI reference ... or an empty
        // string."
        case(
            "xmlns:p",
            "urn:bad namespace",
            "urn:bad namespace",
            InvalidNamespaceName,
        ),
        case("xmlns", "urn:bad%ZZ", "urn:bad%ZZ", InvalidNamespaceName),
        case("xmlns:p", "urn:a&lt;b", "urn:a<b", InvalidNamespaceName),
        case("xmlns:p", "urn:a&#9;b", "urn:a\tb", InvalidNamespaceName),
    ]
};

/// Every binding rule, through the scanner, both documents, the stream reader and the writer:
/// the readers report the same [`XmlSyntaxProblem::NamespaceBinding`] for the declaration on a
/// root, on a nested element, and before an attribute that uses its prefix; the writer reports
/// the same problem as [`XmlDataProblem::InvalidNamespaceBinding`].
#[test]
fn namespaces_3_and_5_reject_each_broken_binding_on_every_path() {
    for case in BINDING_CASES {
        let BindingCase {
            declaration,
            source,
            value,
            problem,
        } = *case;
        let mut documents = vec![
            format!(r#"<r {declaration}="{source}"/>"#),
            format!(r#"<r xmlns:q="urn:q"><c {declaration}="{source}"></c></r>"#),
        ];
        if declaration == "xmlns:p" {
            documents.push(format!(r#"<r><p:c p:a="1" {declaration}="{source}"/></r>"#));
        }
        for document in &documents {
            assert_rejected(
                document.as_bytes(),
                XmlSyntaxProblem::NamespaceBinding(problem),
            );
        }

        let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
        let result = writer.start_element("r", [(declaration, value)]);
        assert!(
            matches!(
                result,
                Err(XmlError::InvalidData(XmlDataProblem::InvalidNamespaceBinding(found)))
                    if found == problem
            ),
            "writer: {declaration}={value:?} must be {problem:?}, got {result:?}"
        );
    }
}

/// The declarations the binding rules allow: undeclaring the default namespace (§6.2, "The
/// attribute value in a default namespace declaration MAY be empty") and binding `xml` to its own
/// namespace name (§3, "It MAY, but need not, be declared").
#[test]
fn namespaces_3_and_6_2_accept_default_undeclaration_and_the_xml_prefix_bound_to_its_own_name() {
    for input in [
        br#"<r xmlns=""/>"#.as_slice(),
        br#"<r xmlns="urn:x"><c xmlns=""/></r>"#,
        br#"<r xmlns:xml="http://www.w3.org/XML/1998/namespace" xml:lang="en"/>"#,
        br#"<r><xml:c xmlns:xml="http://www.w3.org/XML/1998/namespace"/></r>"#,
        br#"<p:r xmlns:p="urn&#58;x"/>"#,
    ] {
        assert_accepted(input);
    }

    for (declaration, value) in [("xmlns", ""), ("xmlns:xml", XML_NAMESPACE)] {
        let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
        writer
            .empty_element("r", [(declaration, value), ("xml:lang", "en")])
            .unwrap_or_else(|error| panic!("writer rejected {declaration}={value:?}: {error:?}"));
        let output = writer.finish().expect("finish");
        assert_accepted(&output);
    }
}
