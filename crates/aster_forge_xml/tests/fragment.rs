//! `XmlFragment` contract: one self-contained form, whichever constructor made it.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_xml::{
    BorrowedDocument, ParseOptions, Whitespace, XmlDataProblem, XmlError, XmlFragment,
    XmlSafetyError, XmlSafetyPolicy, XmlStreamEvent, XmlStreamReader, XmlStreamWriter,
    XmlWriteOptions,
};

#[path = "fragment/generated.rs"]
mod generated;

const POLICY: XmlSafetyPolicy = XmlSafetyPolicy::untrusted();

/// Takes the first child of the root out of `document` with every constructor, checks that all of
/// them give the same fragment, and returns it.
fn first_child(document: &str) -> XmlFragment {
    let trimmed = BorrowedDocument::parse_with_options(
        document.as_bytes(),
        &ParseOptions::new().whitespace(Whitespace::Trimmed),
    )
    .expect("document");
    let element = trimmed.root().child_elements().next().expect("child");
    let fragment = XmlFragment::from_element(element, POLICY).expect("fragment");

    let mut reader = XmlStreamReader::new(document.as_bytes(), POLICY).expect("reader");
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    while !matches!(
        reader.read_event().expect("event"),
        XmlStreamEvent::Start(_) | XmlStreamEvent::Empty(_)
    ) {}
    let captured = reader
        .capture_current(POLICY.max_input_bytes)
        .expect("capture");
    assert_eq!(captured, fragment, "{document}");
    while !matches!(reader.read_event().expect("rest"), XmlStreamEvent::Eof) {}

    assert_eq!(stored(fragment.as_str()), fragment, "{document}");
    fragment
}

fn stored(xml: &str) -> XmlFragment {
    XmlFragment::from_stored(xml.as_bytes(), POLICY).expect("stored fragment")
}

/// RFC 4918 §4.3 needs every character of a property value. The document here is parsed with
/// trimming, which must not reach the fragment.
#[test]
fn character_data_is_kept() {
    for (source, expected) in [
        (
            "<r><p xmlns='u'> Tom &amp; Jerry\n</p></r>",
            "<p xmlns=\"u\"> Tom &amp; Jerry\n</p>",
        ),
        (
            "<r><p xmlns='u'>a&#32;<b> </b>&#x9;</p></r>",
            "<p xmlns=\"u\">a <b> </b>\t</p>",
        ),
        // XML 1.0 §2.11: a literal CRLF or CR is a line feed, a referenced one is itself.
        (
            "<r><p xmlns='u'>a\r\nb\rc&#13;d</p></r>",
            "<p xmlns=\"u\">a\nb\nc&#13;d</p>",
        ),
        // Only what must be escaped is.
        (
            "<r><p xmlns='u'>&quot;&apos;&gt;]&gt;&#x4E2D;&lt;</p></r>",
            "<p xmlns=\"u\">\"'>]>中&lt;</p>",
        ),
    ] {
        assert_eq!(first_child(source).as_str(), expected);
    }
}

#[test]
fn cdata_is_kept_byte_for_byte() {
    let source = "<p xmlns=\"u\"> <![CDATA[ <a>&amp;\r\n]] ]]><![CDATA[]]>x</p>";
    assert_eq!(first_child(&format!("<r>{source}</r>")).as_str(), source);
}

/// Dropping a comment joins the text around it, which must not form a `]]>`.
#[test]
fn comments_and_processing_instructions_are_dropped() {
    assert_eq!(
        first_child("<r><p xmlns='u'>a<!--c-->b<?i x?><q><!----></q>]]<!---->>]]<?i?>></p></r>")
            .as_str(),
        "<p xmlns=\"u\">ab<q/>]]&gt;]]&gt;</p>"
    );
}

#[test]
fn only_used_bindings_are_hoisted() {
    for (source, expected) in [
        // `b` is used by a descendant and `c` by an attribute; `a` and the default are not used.
        (
            "<r xmlns='d' xmlns:a='a' xmlns:b='b' xmlns:c='c' xmlns:x='x'><x:p><b:q c:k='1'/></x:p></r>",
            "<x:p xmlns:x=\"x\" xmlns:b=\"b\" xmlns:c=\"c\"><b:q c:k=\"1\"/></x:p>",
        ),
        // An unprefixed element below a prefixed root takes the outer default namespace.
        (
            "<r xmlns='d' xmlns:x='x'><x:p><q/></x:p></r>",
            "<x:p xmlns:x=\"x\" xmlns=\"d\"><q/></x:p>",
        ),
        // Without one it is in no namespace, wherever the fragment goes later.
        ("<r><p><q/></p></r>", "<p xmlns=\"\"><q/></p>"),
        (
            "<x:r xmlns:x='x'><x:p><q/></x:p></x:r>",
            "<x:p xmlns:x=\"x\" xmlns=\"\"><q/></x:p>",
        ),
        ("<r xmlns='d'><p xmlns=''/></r>", "<p xmlns=\"\"/>"),
        // The element's own declarations stay, used or not, and shadow the outer ones.
        (
            "<r xmlns:a='outer'><p xmlns='d' xmlns:n='n'><a:q xmlns:a='inner'/><a:q/></p></r>",
            "<p xmlns=\"d\" xmlns:n=\"n\" xmlns:a=\"outer\"><a:q xmlns:a=\"inner\"/><a:q/></p>",
        ),
        // Namespace names are the normalized values.
        (
            "<r xmlns:a='urn:&#x61;&amp;b'><a:p/></r>",
            "<a:p xmlns:a=\"urn:a&amp;b\"/>",
        ),
        (
            "<r xmlns='d'><p xml:space='preserve'/></r>",
            "<p xml:space=\"preserve\" xmlns=\"d\"/>",
        ),
    ] {
        assert_eq!(first_child(source).as_str(), expected);
    }
}

/// XML Schema and `XPath` use prefixes in values. The first case is the example of RFC 4316 §4.
#[test]
fn a_binding_whose_prefix_begins_a_word_of_content_is_hoisted() {
    for (source, expected) in [
        (
            "<r xmlns:xs='S' xmlns:xsi='I' xmlns:Z='Z'><Z:p xsi:type='xs:boolean'>false</Z:p></r>",
            "<Z:p xsi:type=\"xs:boolean\" xmlns:Z=\"Z\" xmlns:xsi=\"I\" xmlns:xs=\"S\">false</Z:p>",
        ),
        (
            "<r xmlns:a='A' xmlns:b='B' xmlns:c='C'><p xmlns='u'>/a:x[<q/>b&#58;y<![CDATA[ c:z]]></p></r>",
            "<p xmlns=\"u\" xmlns:a=\"A\" xmlns:b=\"B\" xmlns:c=\"C\">/a:x[<q/>b:y<![CDATA[ c:z]]></p>",
        ),
        // Text after an attribute, a word that goes on in CDATA, and an operator before a name.
        (
            "<r xmlns:a='A' xmlns:b='B' xmlns:c='C'><p xmlns='u' k='v'>a:x b<![CDATA[:y]]> -c:z</p></r>",
            "<p xmlns=\"u\" k=\"v\" xmlns:a=\"A\" xmlns:b=\"B\" xmlns:c=\"C\">a:x b<![CDATA[:y]]> -c:z</p>",
        ),
        // Not a prefix, not bound outside, or bound in the element itself.
        (
            "<r xmlns:a='A' xmlns:b='B'><p xmlns='u' xmlns:b='inner'>xa:y a : http://h b:x xmlns:q xml:q</p></r>",
            "<p xmlns=\"u\" xmlns:b=\"inner\">xa:y a : http://h b:x xmlns:q xml:q</p>",
        ),
        // One namespace name under two prefixes.
        (
            "<r xmlns:a='A' xmlns:b='A'><a:p b:k='1'><b:q/></a:p></r>",
            "<a:p b:k=\"1\" xmlns:a=\"A\" xmlns:b=\"A\"><b:q/></a:p>",
        ),
    ] {
        assert_eq!(first_child(source).as_str(), expected);
    }
}

#[test]
fn a_byte_order_mark_is_no_part_of_the_element() {
    let source = "\u{feff}<r xmlns:a='A'><a:p>x</a:p></r>";
    assert_eq!(first_child(source).as_str(), "<a:p xmlns:a=\"A\">x</a:p>");
    let stored = XmlFragment::from_stored("\u{feff}<p xmlns=''/>".as_bytes(), POLICY);
    assert_eq!(stored.expect("stored").as_str(), "<p xmlns=\"\"/>");
}

#[test]
fn the_root_names_are_read_from_the_fragment() {
    for (source, prefix, name, namespace) in [
        ("<r xmlns:a='u&amp;'><a:p/></r>", Some("a"), "p", Some("u&")),
        ("<r xmlns='d'><p/></r>", None, "p", Some("d")),
        ("<r xmlns='d'><p xmlns='e'/></r>", None, "p", Some("e")),
        ("<r xmlns='d'><p xmlns=''/></r>", None, "p", None),
        ("<r><属性/></r>", None, "属性", None),
    ] {
        let fragment = first_child(source);
        assert_eq!(
            (fragment.prefix(), fragment.name(), fragment.namespace()),
            (prefix, name, namespace)
        );
    }
}

/// RFC 4918 §4.3: the `xml:lang` in scope belongs to a property value.
#[test]
fn the_root_inherits_xml_lang() {
    for (source, expected) in [
        (
            "<r xml:lang='de'><p xmlns='u'/></r>",
            "<p xmlns=\"u\" xml:lang=\"de\"/>",
        ),
        (
            "<r xml:lang='de'><p xmlns='u' xml:lang='en'/></r>",
            "<p xmlns=\"u\" xml:lang=\"en\"/>",
        ),
        (
            "<r xml:lang='de'><p xmlns='u' xml:lang=''/></r>",
            "<p xmlns=\"u\" xml:lang=\"\"/>",
        ),
        // "No language" is inherited too.
        (
            "<r xml:lang=''><p xmlns='u'/></r>",
            "<p xmlns=\"u\" xml:lang=\"\"/>",
        ),
    ] {
        assert_eq!(first_child(source).as_str(), expected);
    }
    // The nearest ancestor counts, and a closed sibling does not.
    let source = "<r xml:lang='a'><b xml:lang='b'><c xml:lang='c'/><d xml:lang='d'></d><p xmlns='u'/></b></r>";
    let expected = "<p xmlns=\"u\" xml:lang=\"b\"/>";
    let document = BorrowedDocument::parse(source.as_bytes()).expect("document");
    let element = document
        .root()
        .descendants()
        .find(|element| element.name() == "p")
        .expect("p");
    let fragment = XmlFragment::from_element(element, POLICY).expect("fragment");
    assert_eq!(fragment.as_str(), expected);
    let mut reader = XmlStreamReader::new(source.as_bytes(), POLICY).expect("reader");
    loop {
        match reader.read_event().expect("event") {
            XmlStreamEvent::Empty(start) if start.name().local() == "p" => break,
            XmlStreamEvent::Eof => panic!("p is in the document"),
            _ => {}
        }
    }
    assert_eq!(reader.capture_current(1024).expect("capture"), fragment);
}

#[test]
fn attribute_values_are_normalized_and_quoted_with_the_rarer_quote() {
    assert_eq!(
        first_child(
            "<r><p xmlns='u' a = 'x\ty&#9;&#10;&#13;' b='&#34;' c=\"'\" d='\"\"&#39;' e='>&lt;&amp;'></p ></r>"
        )
        .as_str(),
        "<p xmlns=\"u\" a=\"x y&#9;&#10;&#13;\" b='\"' c=\"'\" d='\"\"&#39;' e=\">&lt;&amp;\"/>"
    );
}

/// The prolog and everything after the root are read and left out.
#[test]
fn a_stored_value_is_one_complete_document() {
    assert_eq!(
        stored("<?xml version=\"1.0\"?><!--c--><p>&quot;</p>\n<?i?>").as_str(),
        "<p xmlns=\"\">\"</p>"
    );
    for malformed in [
        "",
        "text",
        "<!--c-->",
        "<p>",
        "<p/><q/>",
        "<p/>text",
        "<a:p/>",
        "<p>&unknown;</p>",
        "<!DOCTYPE p><p/>",
    ] {
        assert!(
            XmlFragment::from_stored(malformed.as_bytes(), POLICY).is_err(),
            "{malformed}"
        );
    }
}

/// XML 1.0 §2.2 `Char`. The parser accepts these, but no other XML reader would.
#[test]
fn forbidden_characters_are_refused() {
    for xml in [
        "<p>&#1;</p>",
        "<p>\u{1}</p>",
        "<p k='&#xFFFE;'/>",
        "<p><![CDATA[\u{1}]]></p>",
    ] {
        assert!(matches!(
            XmlFragment::from_stored(xml.as_bytes(), POLICY),
            Err(XmlError::InvalidData(XmlDataProblem::ForbiddenCharacter))
        ));
    }
}

#[test]
fn the_policy_limits_the_result() {
    let source = "<r xmlns:a='urn:a' xml:lang='en'><a:p k='1'><q/>t<![CDATA[\r\n]]></a:p></r>";
    let expected =
        "<a:p k=\"1\" xmlns:a=\"urn:a\" xmlns=\"\" xml:lang=\"en\"><q/>t<![CDATA[\r\n]]></a:p>";
    let document = BorrowedDocument::parse(source.as_bytes()).expect("document");
    let element = document.root().child_elements().next().expect("child");
    let exact = XmlSafetyPolicy {
        max_input_bytes: expected.len(),
        max_depth: 2,
        max_attributes_per_element: 4,
        max_namespace_bindings: 2,
        max_elements: 2,
        max_text_bytes: 2,
        max_events: 5,
    };
    let fragment = XmlFragment::from_element(element, exact).expect("exact limits");
    assert_eq!(fragment.as_str(), expected);
    assert_eq!(
        XmlFragment::from_stored(expected.as_bytes(), exact).expect("exact limits"),
        fragment
    );
    for (policy, error) in [
        (
            XmlSafetyPolicy {
                max_input_bytes: expected.len() - 1,
                ..exact
            },
            XmlSafetyError::InputTooLarge,
        ),
        (
            XmlSafetyPolicy {
                max_depth: 1,
                ..exact
            },
            XmlSafetyError::TooDeep,
        ),
        (
            XmlSafetyPolicy {
                max_attributes_per_element: 3,
                ..exact
            },
            XmlSafetyError::TooManyAttributes,
        ),
        (
            XmlSafetyPolicy {
                max_namespace_bindings: 1,
                ..exact
            },
            XmlSafetyError::TooManyNamespaces,
        ),
        (
            XmlSafetyPolicy {
                max_elements: 1,
                ..exact
            },
            XmlSafetyError::TooManyElements,
        ),
        (
            XmlSafetyPolicy {
                max_text_bytes: 1,
                ..exact
            },
            XmlSafetyError::TextTooLarge,
        ),
        (
            XmlSafetyPolicy {
                max_events: exact.max_events - 1,
                ..exact
            },
            XmlSafetyError::TooManyEvents,
        ),
        (
            XmlSafetyPolicy {
                max_events: 0,
                ..exact
            },
            XmlSafetyError::InvalidPolicy,
        ),
    ] {
        for result in [
            XmlFragment::from_element(element, policy),
            XmlFragment::from_stored(expected.as_bytes(), policy),
        ] {
            assert!(
                matches!(&result, Err(XmlError::Safety(actual)) if *actual == error),
                "{error:?}: {result:?}"
            );
        }
    }
}

#[test]
fn the_writer_embeds_a_fragment_as_it_is() {
    let plain = first_child("<r><p> a&amp;b <q/></p></r>");
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    assert!(matches!(
        writer.write_fragment(&plain),
        Err(XmlError::InvalidData(XmlDataProblem::FragmentWithoutParent))
    ));
    writer
        .start_element("root", [("xmlns", "urn:writer")])
        .expect("root");
    writer.write_fragment(&plain).expect("fragment");
    writer.end_element().expect("root end");
    let output = String::from_utf8(writer.finish().expect("document")).expect("UTF-8");
    assert_eq!(
        output,
        "<root xmlns=\"urn:writer\"><p xmlns=\"\"> a&amp;b <q/></p></root>"
    );
    // The writer's default namespace does not reach the fragment.
    let document = BorrowedDocument::parse(output.as_bytes()).expect("output");
    let names = document
        .root()
        .descendants()
        .map(|element| (element.name(), element.namespace()))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [("root", Some("urn:writer")), ("p", None), ("q", None)]
    );
}

#[test]
fn a_fragment_counts_toward_the_writer_limits() {
    let fragment = stored("<a:p xmlns:a='a'><a:q xmlns:b='b' k='1' l='2'/></a:p>");
    // The writer adds one element with one declaration: `<r xmlns:z="z">` and `</r>`.
    let exact = XmlWriteOptions::new()
        .max_depth(3)
        .max_attributes_per_element(3)
        .max_namespace_bindings(3)
        .max_output_bytes("<r xmlns:z=\"z\"></r>".len() + fragment.as_str().len());
    let write = |options| {
        let mut writer = XmlStreamWriter::with_options(Vec::new(), options)?;
        writer.start_element("r", [("xmlns:z", "z")])?;
        writer.write_fragment(&fragment)?;
        writer.end_element()?;
        writer.finish()
    };
    assert_eq!(
        write(exact).expect("exact limits").len(),
        exact.max_output_bytes
    );
    for (options, error) in [
        (exact.max_depth(2), XmlSafetyError::TooDeep),
        (
            exact.max_attributes_per_element(2),
            XmlSafetyError::TooManyAttributes,
        ),
        (
            exact.max_namespace_bindings(2),
            XmlSafetyError::TooManyNamespaces,
        ),
        (
            exact.max_output_bytes("<r xmlns:z=\"z\">".len() + fragment.as_str().len() - 1),
            XmlSafetyError::OutputTooLarge,
        ),
    ] {
        let result = write(options);
        assert!(
            matches!(&result, Err(XmlError::Safety(actual)) if *actual == error),
            "{error:?}: {result:?}"
        );
    }
}

#[test]
fn deep_fragments_need_no_recursion() {
    const DEPTH: usize = 25_000;
    let xml = format!(
        "<n xmlns=\"\">{}<n/>{}</n>",
        "<n>".repeat(DEPTH - 2),
        "</n>".repeat(DEPTH - 2)
    );
    let policy = XmlSafetyPolicy {
        max_depth: DEPTH,
        ..POLICY
    };
    let fragment = XmlFragment::from_stored(xml.as_bytes(), policy).expect("deep fragment");
    assert_eq!(fragment.as_str(), xml);
    let document = BorrowedDocument::parse_with_options(
        xml.as_bytes(),
        &ParseOptions::new().safety_policy(policy),
    )
    .expect("deep document");
    assert_eq!(
        XmlFragment::from_element(document.root(), policy).expect("deep element"),
        fragment
    );
}
