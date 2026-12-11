//! Well-formedness rules of XML 1.0 (Fifth Edition) and Namespaces in XML 1.0 that every
//! complete-document entry point enforces: the event scanner, the arena DOM and the stream reader.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::io::{BufReader, Cursor};

use aster_forge_xml::{
    BorrowedDocument, ElementRef, OwnedDocument, XmlDataProblem, XmlError,
    XmlNamespaceBindingProblem, XmlSafetyError, XmlSafetyPolicy, XmlStreamEvent, XmlStreamReader,
    XmlStreamWriter, XmlSyntaxProblem, validate_xml_input,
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
        // Only the first one is a byte order mark.
        "\u{feff}\u{feff}<a/>".as_bytes(),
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

/// XML 1.0 §2.4: character data contains no `]]>`, which ends only a CDATA section.
#[test]
fn xml_2_4_rejects_a_cdata_end_in_text() {
    for input in [
        b"<a>]]></a>".as_slice(),
        b"<a>x]]]>y</a>",
        b"<a><b/>&amp;]]></a>",
    ] {
        assert_rejected(input, XmlSyntaxProblem::CdataEndInText);
    }
    for input in [
        b"<a k=\"]]>\">]]&gt;]&#93;>]] >]]<!---->></a>".as_slice(),
        b"<a><![CDATA[]]]]>></a>",
    ] {
        assert_accepted(input);
    }
}

/// XML 1.0 §3.1 `STag ::= '<' Name (S Attribute)* S? '>'`, and Well-formedness constraint: No < in
/// Attribute Values.
#[test]
fn xml_3_1_rejects_attributes_without_white_space_and_values_with_a_less_than_sign() {
    for input in [
        br#"<a k="1"l="2"/>"#.as_slice(),
        br"<a k='1'l='2'></a>",
        br#"<a><b xmlns:p="p"p:k="1"/></a>"#,
        br#"<a k="<"/>"#,
        br"<a k='1' l='x<y'></a>",
    ] {
        assert_rejected(input, XmlSyntaxProblem::Attribute);
    }
    assert_accepted(b"<a k = '\"' l\n=\n\"'>&lt;\"\tm='' ></a >");
}

/// XML 1.0 §4.1 and §3.1 `AttValue`: the references in an attribute value are valid in every entry
/// point, also in the scanner, which does not keep the values.
#[test]
fn xml_4_1_rejects_invalid_references_in_attribute_values() {
    for input in [
        br#"<a k="&x;"/>"#.as_slice(),
        br#"<a k="a & b"/>"#,
        br#"<a k="&#0;"/>"#,
        br#"<a k="&amp"></a>"#,
    ] {
        assert_rejected(input, XmlSyntaxProblem::Reference);
    }
    assert_accepted(br#"<a k="&amp;&lt;&gt;&quot;&apos;&#65;&#x42;"/>"#);
}

/// Action URLs of WOPI discovery documents have placeholders in angle brackets. These are the forms
/// that Microsoft 365, Collabora Online and ONLYOFFICE servers send: `<` is always escaped.
#[test]
fn wopi_discovery_action_urls_are_accepted() {
    for url in [
        "https://excel.officeapps.live.com/x/_layouts/xlviewerinternal.aspx?&lt;ui=UI_LLCC&amp;&gt;&lt;rs=DC_LLCC&amp;&gt;",
        "http://127.0.0.1:9980/loleaflet/d12ab86/loleaflet.html?",
        "https://office.example/hosting/wopi/word/view?embed=1&amp;&lt;rs=DC_LLCC&amp;&gt;&lt;wopisrc=WOPI_SOURCE&amp;&gt;&amp;",
    ] {
        assert_accepted(
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><wopi-discovery><net-zone name=\"external-https\"><app name=\"Excel\" checkLicense=\"true\"><action name=\"view\" ext=\"ods\" default=\"true\" urlsrc=\"{url}\"/></app></net-zone></wopi-discovery>"
            )
            .as_bytes(),
        );
    }
}

/// XML 1.0 §2.11: a literal CRLF or CR is read as one line feed, in text and in CDATA. A carriage
/// return written as a reference stays.
#[test]
fn xml_2_11_normalizes_line_ends() {
    let input = b"<a>1\r\n2\r3\n4&#13;\n5\r\r\n<![CDATA[6\r\n7\r]]></a>";
    let expected = "1\n2\n3\n4\r\n5\n\n6\n7\n";
    let document = BorrowedDocument::parse(input.as_slice()).expect("document");
    assert_eq!(document.root().text().as_deref(), Some(expected));
    let mut reader =
        XmlStreamReader::new(input.as_slice(), XmlSafetyPolicy::untrusted()).expect("reader");
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    assert_eq!(reader.read_text_current().expect("text"), expected);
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

/// Namespaces in XML 1.0 §7: "element and attribute names MUST match the production for
/// `QName`" (§4: `QName ::= PrefixedName | UnprefixedName`, each part an `NCName`, which is an XML 1.0 §2.3
/// `Name` without `:`). The stream reader used to accept every row whose name has a valid first
/// character after a prefix it could resolve.
#[test]
fn namespaces_4_and_7_reject_names_that_are_not_qualified_names() {
    for input in [
        // `NameStartChar` excludes digits, `-`, `.` and U+00B7.
        b"<1a/>".as_slice(),
        b"<r><1a/></r>",
        b"<r><-a></-a></r>",
        b"<.a/>",
        "<\u{B7}a/>".as_bytes(),
        // An empty prefix or local part, or a second colon.
        b"<:a/>",
        b"<a:/>",
        br#"<a:b:c xmlns:a="urn:a"/>"#,
        br#"<r xmlns:a="urn:a"><a:b:c></a:b:c></r>"#,
        // The element name is checked before its prefix is resolved.
        b"<p:1a/>",
        // Attribute names.
        br#"<r 1a="v"/>"#,
        br#"<r :a="v"/>"#,
        br#"<r xmlns:a="urn:a" a:="v"/>"#,
        br#"<r xmlns:a="urn:a" a:b:c="v"/>"#,
        br#"<r><c xmlns:a="urn:a" a:1b="v"/></r>"#,
        // Declaration names: `xmlns:` declares no prefix, and a prefix is an `NCName`.
        br#"<r xmlns:="urn:x"/>"#,
        br#"<r xmlns:1x="urn:x"/>"#,
        br#"<r xmlns:a:b="urn:x"/>"#,
    ] {
        assert_rejected(input, XmlSyntaxProblem::InvalidName);
    }
}

#[test]
fn namespaces_4_and_7_accept_qualified_names() {
    for input in [
        "<_a-b.c/>",
        "<\u{E9}/>",
        "<a\u{B7}b\u{0301}/>",
        "<\u{540D}/>",
        "<r xmlns:p=\"urn:p\" p:a-b.c=\"1\" _x=\"2\"><p:\u{E9}/></r>",
    ] {
        assert_accepted(input.as_bytes());
    }
}

/// Namespaces in XML 1.0 §5, Namespace constraint: Prefix Declared: "The namespace prefix, unless
/// it is xml or xmlns, MUST have been declared in a namespace declaration attribute in either the
/// start-tag of the element where the prefix is used or in an ancestor element". §3: "Element names
/// MUST NOT have the prefix xmlns." Every reader reports one problem; the stream reader used to
/// report `UnknownPrefix` and accepted the `xmlns` element prefix.
#[test]
fn namespaces_5_rejects_unbound_prefixes_with_one_problem() {
    for input in [
        b"<p:r/>".as_slice(),
        b"<p:r></p:r>",
        br#"<r p:a="1"/>"#,
        br#"<p:r p:a="1"/>"#,
        // A declaration's scope ends with its element, empty or not.
        br#"<r><c xmlns:p="urn:p"/><p:d/></r>"#,
        br#"<r><c xmlns:p="urn:p"></c><p:d/></r>"#,
        br#"<r><c xmlns:p="urn:p"/><d p:a="1"/></r>"#,
        // A default namespace binds no prefix.
        br#"<r xmlns="urn:x"><p:c/></r>"#,
        // The `xmlns` prefix is bound only for declarations.
        b"<xmlns:r/>",
        br#"<r xmlns:p="urn:p"><xmlns:c/></r>"#,
        // An attribute's prefix is checked before its value is decoded.
        br#"<r p:a="&bogus;"/>"#,
    ] {
        assert_rejected(input, XmlSyntaxProblem::UnboundPrefix);
    }
}

#[test]
fn namespaces_5_accepts_prefixes_declared_in_scope() {
    for input in [
        b"<xml:r/>".as_slice(),
        br#"<r xml:lang="en"/>"#,
        br#"<p:r xmlns:p="urn:p"><p:c p:a="1"/></p:r>"#,
        br#"<r xmlns:p="urn:p"><c><p:d/></c></r>"#,
        br#"<r><p:c xmlns:p="urn:p" p:a="1"/></r>"#,
    ] {
        assert_accepted(input);
    }
}

/// Namespaces in XML 1.0 §2.3: "In a namespace declaration, the URI reference is the normalized
/// value of the attribute, so replacement of XML character and entity references has already been
/// done before any comparison." The `xml` prefix bound to its own namespace name spelled with a
/// reference is legal (§3, "It MAY, but need not, be declared"); the stream reader used to compare
/// the raw value and reject it as `XmlPrefixRebound`.
#[test]
fn namespaces_2_3_compare_the_normalized_reserved_namespace_name() {
    for input in [
        br#"<r xmlns:xml="http://www.w3.org/XML/1998/namespac&#x65;" xml:lang="en"/>"#.as_slice(),
        br#"<r><c xmlns:xml="http&#58;//www.w3.org/XML/1998/namespace"></c></r>"#,
        br#"<xml:r xmlns:xml="http://www.w3.org/XML/1998/namespac&#101;"/>"#,
    ] {
        assert_accepted(input);
    }
}

/// One element's or attribute's qualified name and namespace name.
type Expanded = (String, Option<String>);

fn document_names<S: AsRef<[u8]>>(root: ElementRef<'_, S>) -> Vec<Expanded> {
    let mut names = Vec::new();
    for element in root.descendants() {
        names.push((
            element.qualified_name().to_owned(),
            element.namespace().map(str::to_owned),
        ));
        for attribute in element.attributes() {
            names.push((
                attribute.qualified_name().to_owned(),
                attribute.namespace().map(str::to_owned),
            ));
        }
    }
    names
}

/// The stream's names in document order, as [`document_names`] lists them: each element, then its
/// attributes other than namespace declarations (which the documents do not list). Every end tag's
/// namespace name must equal its start tag's.
fn stream_names(input: &[u8]) -> Vec<Expanded> {
    let mut reader = XmlStreamReader::new(BufReader::new(input), XmlSafetyPolicy::untrusted())
        .expect("stream reader");
    let mut names = Vec::new();
    let mut open = Vec::new();
    loop {
        let (start, empty) = match reader.read_event().expect("stream event") {
            XmlStreamEvent::Start(start) => (start, false),
            XmlStreamEvent::Empty(start) => (start, true),
            XmlStreamEvent::End(end) => {
                let name = end.name();
                assert_eq!(
                    open.pop(),
                    Some((
                        name.qualified().to_owned(),
                        name.namespace().map(str::to_owned)
                    ))
                );
                continue;
            }
            XmlStreamEvent::Eof => return names,
            _ => continue,
        };
        let name = start.name();
        let element = (
            name.qualified().to_owned(),
            name.namespace().map(str::to_owned),
        );
        names.push(element.clone());
        if !empty {
            open.push(element);
        }
        for attribute in start.attributes() {
            let attribute = attribute.expect("attribute");
            let name = attribute.name().expect("attribute name");
            if name.qualified() == "xmlns" || name.qualified().starts_with("xmlns:") {
                continue;
            }
            names.push((
                name.qualified().to_owned(),
                name.namespace().map(str::to_owned),
            ));
        }
    }
}

/// Namespaces in XML 1.0 §2.3: every reader reports a name's namespace name as the declaration's
/// normalized value. `StreamName::namespace` used to return the raw value (`DA&#x56;:`).
#[test]
fn namespaces_2_3_every_reader_reports_the_normalized_namespace_name() {
    let input = br#"<D:propfind xmlns:D="DA&#x56;:" xmlns="urn:d&#x65;fault" xmlns:x="urn:a&amp;b"><D:prop x:attr="1" D:attr="2" plain="3"><child/><x:e xmlns:x="urn:&#x73;hadow" x:a="4"></x:e><x:e/></D:prop><D:href xmlns="DA&#86;:"><leaf/></D:href></D:propfind>"#;
    let borrowed = BorrowedDocument::parse(input.as_slice()).expect("borrowed document");
    let owned = OwnedDocument::from_reader(Cursor::new(input)).expect("owned document");
    let expected = document_names(borrowed.root());
    let names = |names: &[(&str, Option<&str>)]| -> Vec<Expanded> {
        names
            .iter()
            .map(|(name, namespace)| ((*name).to_owned(), namespace.map(str::to_owned)))
            .collect()
    };
    assert_eq!(
        expected,
        names(&[
            ("D:propfind", Some("DAV:")),
            ("D:prop", Some("DAV:")),
            ("x:attr", Some("urn:a&b")),
            ("D:attr", Some("DAV:")),
            ("plain", None),
            ("child", Some("urn:default")),
            ("x:e", Some("urn:shadow")),
            ("x:a", Some("urn:shadow")),
            ("x:e", Some("urn:a&b")),
            ("D:href", Some("DAV:")),
            ("leaf", Some("DAV:")),
        ])
    );
    assert_eq!(document_names(owned.root()), expected);
    assert_eq!(stream_names(input), expected);

    let mut reader = XmlStreamReader::new(
        BufReader::new(input.as_slice()),
        XmlSafetyPolicy::untrusted(),
    )
    .expect("stream reader");
    let XmlStreamEvent::Start(root) = reader.read_event().expect("root") else {
        panic!("the root is a start tag");
    };
    assert!(root.name().matches("propfind", Some("DAV:")));
    let XmlStreamEvent::Start(prop) = reader.read_event().expect("prop") else {
        panic!("D:prop is a start tag");
    };
    assert!(prop.name().matches("prop", Some("DAV:")));
    assert_eq!(
        prop.attribute_ns("attr", Some("DAV:"))
            .expect("attribute")
            .as_deref(),
        Some("2")
    );
    assert_eq!(
        prop.attribute_ns("attr", Some("urn:a&b"))
            .expect("attribute")
            .as_deref(),
        Some("1")
    );
}

/// `capture_current` declares the namespace names the captured subtree inherits. It used to copy the
/// raw value and escape it again, so `DA&#x56;:` became the namespace name `DA&#x56;:` and
/// `urn:a&amp;b` became `urn:a&amp;b` in the capture.
#[test]
fn capture_declares_the_normalized_inherited_namespace_names() {
    let input = br#"<D:multistatus xmlns:D="DA&#x56;:" xmlns:x="urn:a&amp;b" xmlns="urn:d&#x65;fault"><D:response><x:e x:a="1"/><plain/></D:response></D:multistatus>"#;
    let mut reader = XmlStreamReader::new(
        BufReader::new(input.as_slice()),
        XmlSafetyPolicy::untrusted(),
    )
    .expect("stream reader");
    assert!(matches!(
        reader.read_event().expect("root"),
        XmlStreamEvent::Start(_)
    ));
    let XmlStreamEvent::Start(response) = reader.read_event().expect("response") else {
        panic!("the response is a start tag");
    };
    assert!(response.name().matches("response", Some("DAV:")));
    let captured = reader.capture_current(1024).expect("capture");
    assert_eq!(captured.namespace(), Some("DAV:"));
    let document = BorrowedDocument::parse(captured.as_str().as_bytes()).expect("captured XML");
    let root = document.root();
    assert_eq!(root.namespace(), Some("DAV:"));
    assert_eq!(
        document_names(root),
        vec![
            ("D:response".to_owned(), Some("DAV:".to_owned())),
            ("x:e".to_owned(), Some("urn:a&b".to_owned())),
            ("x:a".to_owned(), Some("urn:a&b".to_owned())),
            ("plain".to_owned(), Some("urn:default".to_owned())),
        ]
    );
}
