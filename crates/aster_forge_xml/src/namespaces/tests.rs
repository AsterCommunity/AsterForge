//! Looking up prefixes and checking names costs time in proportion to the document, however long
//! its namespace names and prefixes are.

use std::fmt::Write as _;

use super::work;
use crate::{
    BorrowedDocument, XmlFragment, XmlSafetyPolicy, XmlStreamEvent, XmlStreamReader,
    XmlStreamWriter, validate_xml_input,
};

const POLICY: XmlSafetyPolicy = XmlSafetyPolicy::untrusted();

/// Checks that every reader, and the writer given the same elements, compares at most `factor`
/// bytes for each byte of `document`.
fn assert_linear(document: &str, factor: usize) {
    let bytes = document.as_bytes();
    let limit = factor * bytes.len();
    for (path, work) in [
        (
            "scanner",
            work::of(|| validate_xml_input(bytes, POLICY).expect("scanner")),
        ),
        (
            "document",
            work::of(|| drop(BorrowedDocument::parse(bytes).expect("document"))),
        ),
        (
            "fragment",
            work::of(|| drop(XmlFragment::from_stored(bytes, POLICY).expect("fragment"))),
        ),
        ("writer", work::of(|| copy(bytes))),
    ] {
        assert!(
            work <= limit,
            "{path}: {work} bytes compared, limit {limit}"
        );
    }
}

/// Writes every element of `document` with the stream writer.
fn copy(document: &[u8]) {
    let mut reader = XmlStreamReader::new(document, POLICY).expect("reader");
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    loop {
        let (start, empty) = match reader.read_event().expect("event") {
            XmlStreamEvent::Start(start) => (start, false),
            XmlStreamEvent::Empty(start) => (start, true),
            XmlStreamEvent::End(_) => {
                writer.end_element().expect("end");
                continue;
            }
            XmlStreamEvent::Eof => break,
            _ => continue,
        };
        let attributes = start
            .attributes()
            .map(|attribute| {
                let attribute = attribute.expect("attribute");
                let name = attribute.name().expect("name").qualified().to_owned();
                (name, attribute.into_value().expect("value").into_owned())
            })
            .collect::<Vec<_>>();
        let attributes = attributes
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()));
        if empty {
            writer.empty_element(start.name().qualified(), attributes)
        } else {
            writer.start_element(start.name().qualified(), attributes)
        }
        .expect("start");
    }
    writer.finish().expect("document");
}

/// `count` elements with `attributes` attributes each, all with the prefix `a`.
fn elements(count: usize, attributes: usize) -> String {
    let mut output = String::new();
    for _ in 0..count {
        output.push_str("<a:e");
        for index in 0..attributes {
            let _ = write!(output, " a:k{index}=\"\"");
        }
        output.push_str("/>");
    }
    output
}

#[test]
fn a_long_namespace_name_is_compared_only_where_it_is_declared() {
    let long = "x".repeat(200_000);
    let elements = elements(50, 200);
    assert_linear(&format!("<r xmlns:a=\"urn:{long}\">{elements}</r>"), 8);
    // The same length, and different only at the end.
    assert_linear(
        &format!("<r xmlns:a=\"urn:{long}a\" xmlns:b=\"urn:{long}b\">{elements}</r>"),
        8,
    );
}

#[test]
fn many_long_prefixes_in_scope_cost_their_length_once() {
    let mut declarations = String::from(" xmlns:a=\"urn:a\"");
    for index in 0..127 {
        let _ = write!(
            declarations,
            " xmlns:p{}{index:03}=\"urn:p\"",
            "x".repeat(4_000)
        );
    }
    // Each lookup of `a` compares at most one byte for each of the 128 prefixes in scope.
    assert_linear(
        &format!("<a:r{declarations}>{}</a:r>", elements(50, 200)),
        128,
    );
}
