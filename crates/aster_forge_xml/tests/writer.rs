//! Streaming writer contract tests: escaping, namespaces, limits, and lifecycle.
use std::io::{self, Write};

use aster_forge_xml::{
    BorrowedDocument, DocumentDeclaration, XmlError, XmlSafetyError, XmlStreamWriter,
    XmlWriteAttribute, XmlWriteOptions,
};

fn finish(writer: XmlStreamWriter<Vec<u8>>) -> Vec<u8> {
    writer.finish().expect("writer should finish")
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "The assertion helper intentionally accepts temporary writer Results directly."
)]
fn assert_invalid_data(result: Result<(), XmlError>) {
    assert!(matches!(result, Err(XmlError::InvalidData(_))));
}

#[test]
fn writes_namespace_aware_webdav_multistatus_and_reparses() {
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    writer
        .start_element("D:multistatus", [("xmlns:D", "DAV:")])
        .expect("root");
    writer.start("D:response").expect("response");
    writer.start("D:href").expect("href");
    writer.text("/files/a&b").expect("text");
    writer.end_element().expect("href end");
    writer
        .empty_element(
            "x:color",
            [
                XmlWriteAttribute::new("xmlns:x", "urn:property"),
                XmlWriteAttribute::new("x:shade", "dark"),
            ],
        )
        .expect("extension property");
    writer.end_element().expect("response end");
    writer.end_element().expect("root end");

    let output = finish(writer);
    assert_eq!(
        output,
        br#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>/files/a&amp;b</D:href><x:color xmlns:x="urn:property" x:shade="dark"/></D:response></D:multistatus>"#
    );
    let document = BorrowedDocument::parse(output.as_slice()).expect("Forge reparses output");
    assert_eq!(document.root().namespace(), Some("DAV:"));
    xmltree::Element::parse(output.as_slice()).expect("xmltree reparses output");
}

#[test]
fn exposes_the_live_sink_without_finishing_document_state() {
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    writer.start("root").expect("root");
    assert_eq!(writer.get_ref(), b"<root>");
    assert_eq!(writer.get_mut().len(), b"<root>".len());
    writer.text("value").expect("text");
    writer.end_element().expect("root end");
    assert_eq!(finish(writer), b"<root>value</root>");
}

#[test]
fn supports_inherited_prefix_default_namespace_and_undeclaration() {
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    writer
        .start_element("root", [("xmlns", "urn:default"), ("xmlns:p", "urn:p")])
        .expect("root");
    writer
        .start_element("p:child", [("p:id", "7")])
        .expect("prefixed child");
    writer
        .empty_element("plain", [("xmlns", "")])
        .expect("default namespace undeclaration");
    writer.end_element().expect("child end");
    writer.end_element().expect("root end");

    let output = finish(writer);
    let document = BorrowedDocument::parse(output.as_slice()).expect("parse output");
    assert_eq!(document.root().namespace(), Some("urn:default"));
    let child = document
        .root()
        .get_child_ns("child", "urn:p")
        .expect("child");
    assert_eq!(child.attribute_ns("id", Some("urn:p")), Some("7"));
    let plain = child.get_child("plain").expect("plain");
    assert_eq!(plain.namespace(), None);
}

#[test]
fn escapes_attribute_and_text_values_once() {
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    writer
        .start_element("root", [("value", "&<>\"'")])
        .expect("root");
    writer.text("&<>\"'").expect("text");
    writer.end_element().expect("root end");
    let output = finish(writer);

    assert_eq!(
        output,
        br#"<root value="&amp;&lt;&gt;&quot;&apos;">&amp;&lt;&gt;&quot;&apos;</root>"#
    );
    let document = BorrowedDocument::parse(output.as_slice()).expect("parse output");
    assert_eq!(document.root().attribute("value"), Some("&<>\"'"));
    assert_eq!(document.root().text().as_deref(), Some("&<>\"'"));
}

#[test]
fn writes_declaration_cdata_comment_processing_instruction_and_empty_root() {
    let options = XmlWriteOptions::new().document_declaration(DocumentDeclaration::Written);
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options).expect("writer");
    writer.comment("before").expect("comment");
    writer
        .processing_instruction("build", Some("id=7"))
        .expect("processing instruction");
    writer.start("root").expect("root");
    writer.cdata("a < b & c").expect("CDATA");
    writer.comment("inside").expect("comment");
    writer.end_element().expect("root end");
    writer.comment("after").expect("comment");

    let output = finish(writer);
    assert_eq!(
        output,
        br#"<?xml version="1.0" encoding="UTF-8"?><!--before--><?build id=7?><root><![CDATA[a < b & c]]><!--inside--></root><!--after-->"#
    );
    BorrowedDocument::parse(output.as_slice()).expect("parse output");

    let mut empty = XmlStreamWriter::new(Vec::new()).expect("writer");
    empty.empty("root").expect("empty root");
    assert_eq!(finish(empty), b"<root/>");
}

#[test]
fn rejects_invalid_document_state_namespaces_names_and_values() {
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    assert_invalid_data(writer.text("outside"));
    assert_invalid_data(writer.cdata("outside"));
    assert_invalid_data(writer.end_element());
    assert_invalid_data(writer.start("p:root"));
    assert_invalid_data(writer.start("1root"));
    assert_invalid_data(writer.start("a:b:c"));
    assert_invalid_data(writer.start_element("root", [("p:id", "7")]));
    assert_invalid_data(writer.start_element("root", [("xmlns:xml", "urn:wrong")]));
    assert_invalid_data(writer.start_element("root", [("xmlns:xmlns", "urn:x")]));
    assert_invalid_data(writer.start_element("root", [("xmlns:p", "")]));
    for namespace in [
        "urn:bad namespace",
        "urn:bad<namespace",
        "urn:bad>namespace",
        "urn:bad\"namespace",
        "urn:bad\\namespace",
        "urn:bad\u{7f}namespace",
        "urn:bad%",
        "urn:bad%2",
        "urn:bad%ZZ",
        "urn:%0G",
    ] {
        assert_invalid_data(writer.start_element("root", [("xmlns:p", namespace)]));
    }
    assert_invalid_data(writer.start_element(
        "root",
        [("xmlns:p", "http://www.w3.org/XML/1998/namespace")],
    ));
    assert_invalid_data(writer.start_element("root", [("xmlns", "http://www.w3.org/2000/xmlns/")]));
    assert_invalid_data(writer.start_element("root", [("x", "\u{0}")]));

    let mut encoded = XmlStreamWriter::new(Vec::new()).expect("encoded namespace writer");
    encoded
        .empty_element("p:root", [("xmlns:p", "urn:valid%20namespace")])
        .expect("valid percent-encoded namespace");
    assert_eq!(
        finish(encoded),
        br#"<p:root xmlns:p="urn:valid%20namespace"/>"#
    );

    writer.start("root").expect("valid root after failures");
    assert_invalid_data(writer.comment("a--b"));
    assert_invalid_data(writer.comment("trailing-"));
    assert_invalid_data(writer.cdata("a]]>b"));
    assert_invalid_data(writer.processing_instruction("xml", None));
    assert_invalid_data(writer.processing_instruction("p:target", None));
    assert_invalid_data(writer.processing_instruction("target", Some("a?>b")));
    assert_invalid_data(writer.text("\u{1}"));
    writer.end_element().expect("root end");
    assert_invalid_data(writer.empty("second"));
}

#[test]
fn rejects_duplicate_attributes_and_mismatched_writer_lifecycle() {
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    assert_invalid_data(writer.start_element("root", [("id", "1"), ("id", "2")]));
    assert_invalid_data(
        writer.start_element("root", [("xmlns:a", "urn:one"), ("xmlns:a", "urn:one")]),
    );
    assert_invalid_data(writer.start_element("root", [("xmlns", "urn:one"), ("xmlns", "urn:two")]));
    assert_invalid_data(writer.start_element(
        "root",
        [
            ("xmlns:a", "urn:same"),
            ("xmlns:b", "urn:same"),
            ("a:id", "1"),
            ("b:id", "2"),
        ],
    ));
    writer.start("root").expect("root");
    assert!(matches!(writer.finish(), Err(XmlError::InvalidData(_))));

    let writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    assert!(matches!(writer.finish(), Err(XmlError::InvalidData(_))));
}

#[test]
fn enforces_exact_depth_attribute_and_output_boundaries() {
    let options = XmlWriteOptions::new().max_depth(2);
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options).expect("writer");
    writer.start("root").expect("depth one");
    writer.start("child").expect("depth two");
    assert!(matches!(
        writer.start("too-deep"),
        Err(XmlError::Safety(XmlSafetyError::TooDeep))
    ));
    writer.end_element().expect("child end");
    writer.end_element().expect("root end");
    finish(writer);

    let options = XmlWriteOptions::new().max_attributes_per_element(2);
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options).expect("writer");
    writer
        .empty_element("root", [("a", "1"), ("b", "2")])
        .expect("exact attribute limit");
    finish(writer);
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options).expect("writer");
    assert!(matches!(
        writer.empty_element("root", [("a", "1"), ("b", "2"), ("c", "3")]),
        Err(XmlError::Safety(XmlSafetyError::TooManyAttributes))
    ));

    let exact = b"<root>123</root>";
    let options = XmlWriteOptions::new().max_output_bytes(exact.len());
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options).expect("writer");
    writer.start("root").expect("root");
    writer.text("123").expect("text");
    writer.end_element().expect("root end");
    assert_eq!(finish(writer), exact);

    let options = XmlWriteOptions::new().max_output_bytes(exact.len() - 1);
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options).expect("writer");
    writer.start("root").expect("root");
    writer.text("123").expect("text");
    assert!(matches!(
        writer.end_element(),
        Err(XmlError::Safety(XmlSafetyError::OutputTooLarge))
    ));
}

struct AlwaysFails;

impl Write for AlwaysFails {
    fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("fixture failure"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("fixture failure"))
    }
}

struct FlushFails(Vec<u8>);

impl Write for FlushFails {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("flush failure"))
    }
}

#[test]
fn preserves_underlying_io_failures() {
    let mut writer = XmlStreamWriter::new(AlwaysFails).expect("writer construction");
    assert!(matches!(writer.empty("root"), Err(XmlError::Io(_))));

    let mut writer = XmlStreamWriter::new(FlushFails(Vec::new())).expect("writer");
    writer.empty("root").expect("root");
    assert!(matches!(writer.finish(), Err(XmlError::Io(_))));
}

#[test]
fn writes_large_response_directly() {
    let responses = 25_000usize;
    let mut writer = XmlStreamWriter::new(Vec::new()).expect("writer");
    writer
        .start_element("D:multistatus", [("xmlns:D", "DAV:")])
        .expect("root");
    for index in 0..responses {
        let href = format!("/files/{index}");
        writer.start("D:response").expect("response");
        writer.start("D:href").expect("href");
        writer.text(&href).expect("href text");
        writer.end_element().expect("href end");
        writer.end_element().expect("response end");
    }
    writer.end_element().expect("root end");
    let output = finish(writer);

    let document = BorrowedDocument::parse(output.as_slice()).expect("parse large output");
    assert_eq!(document.root().child_elements().count(), responses);
}

#[test]
fn writer_bounds_inherited_namespaces_and_keeps_expanded_duplicate_rules() {
    let options = XmlWriteOptions::new().max_namespace_bindings(2);
    let mut writer = XmlStreamWriter::with_options(Vec::new(), options).unwrap();
    writer.start_element("r", [("xmlns:a", "urn:a")]).unwrap();
    writer.empty_element("a:x", [("xmlns:b", "urn:b")]).unwrap();
    assert!(matches!(
        writer.empty_element("a:x", [("xmlns:b", "urn:b"), ("xmlns:c", "urn:c")]),
        Err(XmlError::Safety(XmlSafetyError::TooManyNamespaces))
    ));
    writer.empty_element("a:x", [("xmlns:c", "urn:c")]).unwrap();
    writer.end_element().unwrap();
    writer.finish().unwrap();
    let mut writer = XmlStreamWriter::new(Vec::new()).unwrap();
    assert!(
        writer
            .empty_element(
                "r",
                [
                    ("xmlns:a", "urn:same"),
                    ("xmlns:b", "urn:same"),
                    ("a:x", "1"),
                    ("b:x", "2")
                ]
            )
            .is_err()
    );
    let mut writer = XmlStreamWriter::new(Vec::new()).unwrap();
    let names: Vec<_> = (0..1024).map(|i| format!("a{i}")).collect();
    writer
        .empty_element("r", names.iter().map(|name| (name.as_str(), "value")))
        .unwrap();
    writer.finish().unwrap();
}
