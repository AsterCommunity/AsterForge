//! Streaming reader contract tests: events, namespaces, capture, and limits.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::fmt::Write as _;
use std::io::{BufReader, Cursor};

use aster_forge_xml::{XmlError, XmlSafetyError, XmlSafetyPolicy, XmlStreamEvent, XmlStreamReader};

fn reader(input: &[u8]) -> XmlStreamReader<BufReader<&[u8]>> {
    XmlStreamReader::new(BufReader::new(input), XmlSafetyPolicy::untrusted()).expect("valid policy")
}

#[test]
fn streams_namespace_resolved_names_attributes_and_text() {
    let input =
        br#"<D:root xmlns:D="DAV:" xmlns:x="urn:attr" x:id="7"><D:name>a&amp;b</D:name></D:root>"#;
    let mut reader = reader(input);

    let XmlStreamEvent::Start(root) = reader.read_event().expect("root") else {
        panic!("expected root start");
    };
    assert!(root.name().matches("root", Some("DAV:")));
    assert_eq!(
        root.attribute_ns("id", Some("urn:attr"))
            .expect("attribute")
            .as_deref(),
        Some("7")
    );

    let XmlStreamEvent::Start(name) = reader.read_event().expect("name") else {
        panic!("expected name start");
    };
    assert!(name.name().matches("name", Some("DAV:")));
    let text = reader.read_text_current().expect("direct text");
    assert_eq!(text, "a&b");

    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::End(_))));
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Eof)));
}

#[test]
fn reuses_validated_values_and_captures_equivalent_mixed_content() {
    let input = br#"<root escaped="a&amp;b"><target><![CDATA[x<y]]><!--a &amp; b < c-->&#65;&amp;</target></root>"#;
    let mut reader = reader(input);
    let XmlStreamEvent::Start(root) = reader.read_event().expect("root") else {
        panic!("expected root start");
    };
    let escaped = root
        .attributes()
        .find_map(|attribute| {
            let attribute = attribute.expect("valid attribute");
            (attribute.name().expect("name").qualified() == "escaped").then_some(attribute)
        })
        .expect("escaped attribute");
    assert_eq!(escaped.value().expect("first value"), "a&b");
    assert_eq!(escaped.value().expect("cached value"), "a&b");

    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    let captured = reader.capture_current(1024).expect("captured target");
    assert_eq!(
        captured.as_str(),
        r#"<target xmlns=""><![CDATA[x<y]]>A&amp;</target>"#
    );
}

/// A declaration's value is not kept with the normalized attribute values, so every value, the
/// declarations' included, must still come back normalized and in its own position: declarations
/// before, between and after normalized values, through `value`, `into_value` and the lookups.
#[test]
fn declaration_values_stay_normalized_and_keep_later_values_aligned() {
    let input = br#"<D:r a="1&amp;" xmlns:D="DA&#x56;:" b="x&#9;y" xmlns:p="urn:&#x70;" p:c="&lt;" d="plain" xmlns="urn:d"/>"#;
    let mut reader = reader(input);
    let XmlStreamEvent::Empty(root) = reader.read_event().expect("root") else {
        panic!("expected an empty root");
    };
    assert!(root.name().matches("r", Some("DAV:")));
    let expected = [
        ("a", None, "1&"),
        ("xmlns:D", Some("http://www.w3.org/2000/xmlns/"), "DAV:"),
        ("b", None, "x\ty"),
        ("xmlns:p", Some("http://www.w3.org/2000/xmlns/"), "urn:p"),
        ("p:c", Some("urn:p"), "<"),
        ("d", None, "plain"),
        ("xmlns", None, "urn:d"),
    ];
    let attributes = root
        .attributes()
        .map(|attribute| attribute.expect("attribute"))
        .collect::<Vec<_>>();
    assert_eq!(attributes.len(), expected.len());
    for (attribute, (qualified, namespace, value)) in attributes.iter().zip(expected) {
        let name = attribute.name().expect("name");
        assert_eq!((name.qualified(), name.namespace()), (qualified, namespace));
        assert_eq!(attribute.value().expect("value"), value, "{qualified}");
    }
    for (attribute, (qualified, _, value)) in attributes.into_iter().zip(expected) {
        assert_eq!(attribute.into_value().expect("value"), value, "{qualified}");
    }
    for (qualified, _, value) in expected {
        assert_eq!(
            root.attribute(qualified).expect("lookup").as_deref(),
            Some(value)
        );
    }
    assert_eq!(
        root.attribute_ns("c", Some("urn:p"))
            .expect("lookup")
            .as_deref(),
        Some("<")
    );
}

#[test]
fn skips_unselected_subtrees_without_a_token_stack() {
    let input =
        b"<root><skip><nested><value>ignored</value></nested></skip><keep>yes</keep></root>";
    let mut reader = reader(input);
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    reader.skip_current().expect("skip subtree");

    let XmlStreamEvent::Start(keep) = reader.read_event().expect("keep") else {
        panic!("expected keep start");
    };
    assert_eq!(keep.name().local(), "keep");
    assert_eq!(reader.read_text_current().expect("keep text"), "yes");
}

#[test]
fn captures_only_the_selected_subtree_with_the_namespaces_it_uses() {
    let input = br#"<D:root xmlns:D="DAV:" xmlns:x="urn:property"><wrapper><x:color shade="dark">a&amp;b</x:color><tail/></wrapper></D:root>"#;
    let mut reader = reader(input);
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    let XmlStreamEvent::Start(color) = reader.read_event().expect("color") else {
        panic!("expected color start");
    };
    assert!(color.name().matches("color", Some("urn:property")));

    let captured = reader.capture_current(1024).expect("captured subtree");
    assert_eq!(
        captured.as_str(),
        r#"<x:color shade="dark" xmlns:x="urn:property">a&amp;b</x:color>"#
    );
    let XmlStreamEvent::Empty(tail) = reader.read_event().expect("tail") else {
        panic!("the reader continues after the captured element");
    };
    assert_eq!(tail.name().local(), "tail");
}

#[test]
fn stream_helpers_require_the_most_recent_start_event() {
    let mut reader = reader(b"<root/>");
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Empty(_))));
    assert!(matches!(
        reader.skip_current(),
        Err(XmlError::InvalidData(_))
    ));
    assert!(matches!(
        reader.read_text_current(),
        Err(XmlError::InvalidData(_))
    ));
    // An empty element is complete, so it can be captured, but only once.
    assert_eq!(
        reader.capture_current(128).expect("empty element").as_str(),
        r#"<root xmlns=""/>"#
    );
    assert!(matches!(
        reader.capture_current(128),
        Err(XmlError::InvalidData(_))
    ));
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Eof)));
}

#[test]
fn stream_enforces_input_depth_attribute_text_and_event_limits() {
    let base = XmlSafetyPolicy::untrusted();
    for (input, policy, expected) in [
        (
            b"<root/>".as_slice(),
            XmlSafetyPolicy {
                max_input_bytes: 6,
                ..base
            },
            XmlSafetyError::InputTooLarge,
        ),
        (
            b"<a><b/></a>".as_slice(),
            XmlSafetyPolicy {
                max_depth: 1,
                ..base
            },
            XmlSafetyError::TooDeep,
        ),
        (
            b"<a x='1' y='2'/>".as_slice(),
            XmlSafetyPolicy {
                max_attributes_per_element: 1,
                ..base
            },
            XmlSafetyError::TooManyAttributes,
        ),
        (
            b"<a>text</a>".as_slice(),
            XmlSafetyPolicy {
                max_text_bytes: 3,
                ..base
            },
            XmlSafetyError::TextTooLarge,
        ),
        (
            b"<a><b/></a>".as_slice(),
            XmlSafetyPolicy {
                max_events: 2,
                ..base
            },
            XmlSafetyError::TooManyEvents,
        ),
    ] {
        let mut reader = XmlStreamReader::new(BufReader::new(input), policy).expect("policy");
        let error = loop {
            match reader.read_event() {
                Ok(XmlStreamEvent::Eof) => panic!("fixture should cross a limit"),
                Ok(_) => {}
                Err(error) => break error,
            }
        };
        assert!(matches!(error, XmlError::Safety(actual) if actual == expected));
    }
}

#[test]
fn nested_namespace_bindings_do_not_reuse_the_attribute_limit() {
    let input = br#"<r xmlns:a="urn:a"><a:c xmlns:b="urn:b"><b:d/></a:c></r>"#;
    let policy = XmlSafetyPolicy {
        max_depth: 4,
        max_attributes_per_element: 1,
        ..XmlSafetyPolicy::untrusted()
    };
    let mut reader =
        XmlStreamReader::new(BufReader::new(input.as_slice()), policy).expect("policy");
    let mut events = 0;
    loop {
        match reader
            .read_event()
            .expect("nested namespace bindings are valid")
        {
            XmlStreamEvent::Eof => break,
            _ => events += 1,
        }
    }
    assert_eq!(events, 5);
}

#[test]
fn stream_rejects_doctype_unknown_prefix_and_multiple_roots() {
    for input in [
        b"<!DOCTYPE root><root/>".as_slice(),
        b"<p:root/>",
        b"<a/><b/>",
    ] {
        let mut reader = reader(input);
        let error = loop {
            match reader.read_event() {
                Ok(XmlStreamEvent::Eof) => panic!("fixture should fail"),
                Ok(_) => {}
                Err(error) => break error,
            }
        };
        assert!(matches!(
            error,
            XmlError::Safety(_) | XmlError::InvalidXml(_)
        ));
    }
}

#[test]
fn selective_capture_enforces_its_own_byte_limit() {
    let mut reader = reader(b"<root><selected>0123456789</selected></root>");
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    assert!(matches!(reader.read_event(), Ok(XmlStreamEvent::Start(_))));
    assert!(matches!(
        reader.capture_current(16),
        Err(XmlError::Safety(XmlSafetyError::InputTooLarge))
    ));
}

#[test]
fn streams_and_selectively_captures_a_hundred_thousand_element_document() {
    let items = 100_000usize;
    let mut input = String::from("<D:multistatus xmlns:D=\"DAV:\">");
    for index in 0..items {
        write!(
            input,
            "<D:response id=\"{index}\"><D:href>/files/{index}</D:href></D:response>"
        )
        .expect("write string fixture");
    }
    input.push_str("</D:multistatus>");
    let policy = XmlSafetyPolicy {
        max_input_bytes: input.len(),
        max_elements: items * 3,
        max_text_bytes: input.len(),
        max_events: items * 8,
        ..XmlSafetyPolicy::untrusted()
    };
    let mut reader = XmlStreamReader::new(BufReader::new(Cursor::new(input.as_bytes())), policy)
        .expect("reader");
    let mut responses = 0usize;
    let mut captured = None;

    loop {
        match reader.read_event().expect("stream event") {
            XmlStreamEvent::Start(start) if start.name().matches("response", Some("DAV:")) => {
                responses += 1;
                if responses == items / 2 {
                    captured = Some(reader.capture_current(256).expect("capture one response"));
                }
            }
            XmlStreamEvent::Eof => break,
            _ => {}
        }
    }

    assert_eq!(responses, items);
    let captured = captured.expect("selected response");
    let selected = items / 2 - 1;
    assert_eq!(
        captured.as_str(),
        format!(
            "<D:response id=\"{selected}\" xmlns:D=\"DAV:\"><D:href>/files/{selected}</D:href></D:response>"
        )
    );
}

#[test]
fn input_limit_consumes_only_one_probe_byte_past_the_boundary() {
    let input = vec![b'x'; 128 * 1024];
    let policy = XmlSafetyPolicy {
        max_input_bytes: 32,
        ..XmlSafetyPolicy::untrusted()
    };
    let mut reader = XmlStreamReader::new(Cursor::new(input), policy).expect("reader");
    let error = loop {
        match reader.read_event() {
            Ok(XmlStreamEvent::Eof) => panic!("fixture should cross the input limit"),
            Ok(_) => {}
            Err(error) => break error,
        }
    };

    assert!(matches!(
        error,
        XmlError::Safety(XmlSafetyError::InputTooLarge)
    ));
    assert_eq!(reader.into_inner().position(), 33);
}

/// The positions around each event cut the input into the events, with a buffer of any size.
#[test]
fn positions_are_where_events_end_and_start() {
    for mark in ["", "\u{feff}"] {
        let declaration = format!("{mark}<?xml version=\"1.0\"?>");
        let events = [
            declaration.as_str(),
            "<r k='é'>",
            "é x",
            "&amp;",
            "<e/>",
            "<![CDATA[ü]]>",
            "<!--c-->",
            "<?p i?>",
            "</r>",
        ];
        let input = events.concat();
        for capacity in [4, 7, 8 * 1024] {
            let input_reader = BufReader::with_capacity(capacity, input.as_bytes());
            let mut reader =
                XmlStreamReader::new(input_reader, XmlSafetyPolicy::untrusted()).expect("policy");
            for expected in events {
                let start = usize::try_from(reader.position()).expect("position");
                reader.read_event().expect("event");
                let end = usize::try_from(reader.position()).expect("position");
                assert_eq!(input.get(start..end), Some(expected), "capacity {capacity}");
            }
            assert!(matches!(
                reader.read_event().expect("end"),
                XmlStreamEvent::Eof
            ));
        }
    }
}

#[test]
fn a_byte_order_mark_counts_toward_the_input_limit() {
    let input = "\u{feff}<r/>";
    for (max_input_bytes, accepted) in [(input.len(), true), (input.len() - 1, false)] {
        let policy = XmlSafetyPolicy {
            max_input_bytes,
            ..XmlSafetyPolicy::untrusted()
        };
        let mut reader = XmlStreamReader::new(input.as_bytes(), policy).expect("policy");
        let result = reader.read_event();
        if accepted {
            assert!(matches!(result, Ok(XmlStreamEvent::Empty(_))));
        } else {
            assert!(matches!(
                result,
                Err(XmlError::Safety(XmlSafetyError::InputTooLarge))
            ));
        }
    }
}
