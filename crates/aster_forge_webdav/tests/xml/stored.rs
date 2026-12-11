//! Client XML that products store: what a request gives them, and how it comes back.

#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::fmt::Write as _;

use aster_forge_webdav::{
    ports::backend::DavProp,
    wire::multistatus::{DavMultiStatusLimits, dav_multistatus_bytes},
    wire::xml::response::{DavMultiStatusItem, DavPropStat},
    wire::xml::{
        DavPropertyElement, DavPropertyPatchAction, DavXmlElement, DavXmlError, DavXmlFragment,
        DavXmlNode, parse_lock_request, parse_propfind_request, parse_proppatch_request,
    },
};
use aster_forge_xml::BorrowedDocument;

fn proppatch(attributes: &str, operations: &str) -> Result<Vec<DavXmlFragment>, DavXmlError> {
    let body = format!(
        "<D:propertyupdate xmlns:D=\"DAV:\" xmlns:A=\"urn:a\"{attributes}>\n  {operations}\n</D:propertyupdate>"
    );
    parse_proppatch_request(body.as_bytes())
        .map(|patches| patches.into_iter().map(|patch| patch.property).collect())
}

fn set(value: &str) -> String {
    format!("<D:set>\n <D:prop>\n{value}\n</D:prop>\n </D:set>")
}

fn stored(name: &str, namespace: Option<&str>, value: Option<&[u8]>) -> DavProp {
    DavProp {
        name: name.to_owned(),
        prefix: namespace.map(|_| "A".to_owned()),
        namespace: namespace.map(str::to_owned),
        xml: value.map(<[u8]>::to_vec),
    }
}

/// The Multi-Status body of one resource with `property`.
fn response(property: DavPropertyElement) -> String {
    let item = DavMultiStatusItem::properties(
        "/file",
        vec![DavPropStat {
            status: 200,
            properties: vec![property],
            error: None,
        }],
    );
    let bytes = dav_multistatus_bytes([item], DavMultiStatusLimits::default()).expect("response");
    String::from_utf8(bytes).expect("UTF-8")
}

/// RFC 4918 §4.3: a property value keeps every character and the `xml:lang` in scope. It goes
/// into the store, out of it and into a response without a change, while the white space between
/// the protocol elements around it means nothing.
#[test]
fn rfc4918_4_3_a_property_value_keeps_its_characters_and_language() {
    let value =
        "<A:title k=\"&lt;1>\"> Tom &amp; Jerry\n <A:b> </A:b>\t<![CDATA[ <c> ]]></A:title>";
    let properties = proppatch(" xml:lang=\"de\"", &set(value)).expect("PROPPATCH");
    let expected = value.replacen(
        "k=\"&lt;1>\"",
        "k=\"&lt;1>\" xmlns:A=\"urn:a\" xml:lang=\"de\"",
        1,
    );
    assert_eq!(properties.len(), 1);
    assert_eq!(properties[0].as_str(), expected);
    assert_eq!(
        (
            properties[0].prefix(),
            properties[0].name(),
            properties[0].namespace()
        ),
        (Some("A"), "title", Some("urn:a"))
    );

    let property = stored("title", Some("urn:a"), Some(expected.as_bytes()));
    let xml = response(DavPropertyElement::from_stored(&property));
    assert!(
        xml.contains(&format!("<D:prop>{expected}</D:prop>")),
        "{xml}"
    );
    BorrowedDocument::parse(xml.as_bytes()).expect("well-formed response");
}

/// XML 1.0 §4.3.3: a body can start with a byte order mark, as .NET clients send it.
#[test]
fn a_byte_order_mark_changes_nothing() {
    let patch = format!(
        "<D:propertyupdate xmlns:D=\"DAV:\">{}</D:propertyupdate>",
        set("<A:p xmlns:A=\"urn:a\">x</A:p>")
    );
    let lock = "<D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>me</D:owner></D:lockinfo>";
    let patches = parse_proppatch_request(patch.as_bytes()).expect("PROPPATCH");
    assert_eq!(
        parse_proppatch_request(format!("\u{feff}{patch}").as_bytes()),
        Ok(patches)
    );
    let request = parse_lock_request(lock.as_bytes()).expect("LOCK");
    assert_eq!(
        parse_lock_request(format!("\u{feff}{lock}").as_bytes()),
        Ok(request)
    );
}

/// The nearest `xml:lang` counts, and `lang` is an ordinary attribute.
#[test]
fn proppatch_values_inherit_only_xml_lang() {
    for (attributes, operation, expected) in [
        (
            " xml:lang=\"de\"",
            "<D:set xml:lang=\"en\"><D:prop><A:p/></D:prop></D:set>",
            "<A:p xmlns:A=\"urn:a\" xml:lang=\"en\"/>",
        ),
        (
            " xml:lang=\"de\"",
            "<D:set><D:prop xml:lang=\"\"><A:p/></D:prop></D:set>",
            "<A:p xmlns:A=\"urn:a\" xml:lang=\"\"/>",
        ),
        (
            " lang=\"de\"",
            "<D:set><D:prop><A:p lang=\"fr\"/></D:prop></D:set>",
            "<A:p lang=\"fr\" xmlns:A=\"urn:a\"/>",
        ),
    ] {
        let properties = proppatch(attributes, operation).expect("PROPPATCH");
        assert_eq!(properties[0].as_str(), expected);
    }
}

#[test]
fn a_lock_owner_keeps_its_characters() {
    let body = "<lockinfo xmlns=\"DAV:\">\n <lockscope><exclusive/></lockscope>\n <locktype><write/></locktype>\n <owner> Tom &amp; Jerry <x/><!--c--></owner>\n</lockinfo>";
    let owner = parse_lock_request(body.as_bytes())
        .expect("LOCK")
        .owner
        .expect("owner");
    assert_eq!(
        owner.as_str(),
        "<owner xmlns=\"DAV:\"> Tom &amp; Jerry <x/></owner>"
    );
    assert_eq!(
        DavXmlFragment::from_stored(owner.as_str().as_bytes()),
        Ok(owner)
    );
}

/// A namespace or `xml:lang` of the request is copied into every value that inherits it. The sum
/// is limited, not only each value.
#[test]
fn proppatch_bounds_the_declarations_copied_into_its_values() {
    let long = "x".repeat(64 * 1024);
    for attributes in [
        format!(" xmlns:L=\"urn:{long}\""),
        format!(" xml:lang=\"{long}\""),
    ] {
        let name = if attributes.contains("xmlns:L") {
            "L:p"
        } else {
            "A:p"
        };
        let one = set(&format!("<{name}/>"));
        assert_eq!(
            proppatch(&attributes, &one.repeat(100)).map(|all| all.len()),
            Ok(100)
        );
        assert_eq!(
            proppatch(&attributes, &one.repeat(200)),
            Err(DavXmlError::TooLarge)
        );
        // Values that do not inherit it cost nothing.
        let own = set("<A:p xml:lang=\"en\"/>").repeat(200);
        assert_eq!(proppatch(&attributes, &own).map(|all| all.len()), Ok(200));
    }
}

#[test]
fn request_bodies_have_at_most_ten_thousand_elements() {
    // `propfind` and `prop` are two of them.
    for (properties, expected) in [(9_998, Ok(())), (9_999, Err(DavXmlError::TooLarge))] {
        let mut body = String::from("<D:propfind xmlns:D=\"DAV:\"><D:prop>");
        for index in 0..properties {
            let _ = write!(body, "<D:p{index}/>");
        }
        body.push_str("</D:prop></D:propfind>");
        assert_eq!(
            parse_propfind_request(body.as_bytes()).map(|_| ()),
            expected
        );
    }
}

/// `<xml:note/>` is a property like any other, but no other prefix can have its namespace and no
/// declaration is needed (Namespaces in XML 1.0 §3).
#[test]
fn a_property_can_be_in_the_namespace_of_the_xml_prefix() {
    let properties = proppatch("", &set("<xml:note>v</xml:note>")).expect("PROPPATCH");
    let namespace = properties[0].namespace();
    assert_eq!(namespace, Some("http://www.w3.org/XML/1998/namespace"));
    assert_eq!(properties[0].as_str(), "<xml:note>v</xml:note>");

    for (value, expected) in [
        (None, "<xml:note/>"),
        (
            Some(properties[0].as_str().as_bytes()),
            "<xml:note>v</xml:note>",
        ),
        (Some("text".as_bytes()), "<xml:note>text</xml:note>"),
    ] {
        let xml = response(DavPropertyElement::from_stored(&stored(
            "note", namespace, value,
        )));
        assert!(
            xml.contains(&format!("<D:prop>{expected}</D:prop>")),
            "{xml}"
        );
        BorrowedDocument::parse(xml.as_bytes()).expect("well-formed response");
    }
}

/// A value is XML with the property's own name, or text. Text is a valid value too: a product can
/// store it through an API of its own.
#[test]
fn a_stored_value_is_xml_with_the_name_of_the_property_or_text() {
    let a = Some("urn:a");
    for (namespace, value, expected) in [
        (a, None, "<A:p xmlns:A=\"urn:a\"/>"),
        (a, Some("".as_bytes()), "<A:p xmlns:A=\"urn:a\"/>"),
        // XML, written as it is stored, with its own prefix.
        (
            a,
            Some(b"<p xmlns=\"urn:a\"> x </p>"),
            "<p xmlns=\"urn:a\"> x </p>",
        ),
        (
            a,
            Some(b"<?xml version=\"1.0\" encoding=\"utf-8\"?><B:p xmlns:B=\"urn:a\">x</B:p>"),
            "<B:p xmlns:B=\"urn:a\">x</B:p>",
        ),
        (None, Some(b"<p>x</p>"), "<p xmlns=\"\">x</p>"),
        // Text.
        (a, Some(b" hello "), "<A:p xmlns:A=\"urn:a\"> hello </A:p>"),
        (None, Some(b"hello"), "<p>hello</p>"),
        (
            a,
            Some(b"<broken & value>"),
            "<A:p xmlns:A=\"urn:a\">&lt;broken &amp; value&gt;</A:p>",
        ),
        // XML with another name is the text a user typed.
        (
            a,
            Some(b"<b xmlns=\"urn:a\"/>"),
            "<A:p xmlns:A=\"urn:a\">&lt;b xmlns=&quot;urn:a&quot;/&gt;</A:p>",
        ),
        (
            a,
            Some(b"<p xmlns=\"urn:b\"/>"),
            "<A:p xmlns:A=\"urn:a\">&lt;p xmlns=&quot;urn:b&quot;/&gt;</A:p>",
        ),
        // No XML document can contain U+0001 or invalid UTF-8, and neither makes the response fail.
        (
            a,
            Some(b"a\x01b\xffc\r"),
            "<A:p xmlns:A=\"urn:a\">a\u{fffd}b\u{fffd}c&#13;</A:p>",
        ),
    ] {
        let property = DavPropertyElement::from_stored(&stored("p", namespace, value));
        assert_eq!((property.name(), property.namespace()), ("p", namespace));
        let xml = response(property);
        assert!(
            xml.contains(&format!("<D:prop>{expected}</D:prop>")),
            "{expected}\n{xml}"
        );
        BorrowedDocument::parse(xml.as_bytes()).expect("well-formed response");
    }
}

/// Stored values keep the limits they were accepted under, which are wider than those of a request
/// today, and every value that is readable fits into a response.
#[test]
fn a_value_at_the_stored_limits_fits_into_a_response() {
    let mut deep = String::from("<A:p xmlns:A=\"urn:a\"");
    for index in 1..128 {
        let _ = write!(deep, " xmlns:n{index}=\"urn:{index}\"");
    }
    deep.push('>');
    deep.push_str(&"<A:c>".repeat(126));
    deep.push_str("<A:c/>");
    deep.push_str(&"</A:c>".repeat(126));
    deep.push_str("</A:p>");
    let fragment = DavXmlFragment::from_stored(deep.as_bytes()).expect("128 levels and bindings");
    assert_eq!(fragment.as_str(), deep);
    let property =
        DavPropertyElement::from_stored(&stored("p", Some("urn:a"), Some(deep.as_bytes())));
    assert_eq!(property, DavPropertyElement::Fragment(fragment));
    assert!(response(property).contains(&deep));

    let too_deep = deep.replacen("<A:c/>", "<A:c><A:c/></A:c>", 1);
    assert_eq!(
        DavXmlFragment::from_stored(too_deep.as_bytes()),
        Err(DavXmlError::TooDeep)
    );
    assert_eq!(
        DavXmlFragment::from_stored(b"<root>\xff</root>"),
        Err(DavXmlError::Malformed)
    );
}

/// A binding ends with the element that declares it, also when it replaced an outer one.
#[test]
fn composed_elements_restore_the_namespace_bindings_they_replace() {
    let element = |name: &str, namespace: Option<&str>, children: Vec<DavXmlElement>| {
        let mut element = DavXmlElement::new(name);
        element.namespace = namespace.map(str::to_owned);
        element.children = children.into_iter().map(DavXmlNode::Element).collect();
        element
    };
    let root = element(
        "p:a",
        Some("urn:1"),
        vec![
            element(
                "p:b",
                Some("urn:2"),
                vec![element(
                    "c",
                    Some("urn:3"),
                    vec![element("d", None, vec![])],
                )],
            ),
            element("p:e", Some("urn:1"), vec![]),
            element("f", None, vec![]),
            element("p:g", Some("urn:2"), vec![]),
        ],
    );
    assert_eq!(
        String::from_utf8(root.to_bytes().expect("XML")).expect("UTF-8"),
        concat!(
            "<p:a xmlns:p=\"urn:1\"><p:b xmlns:p=\"urn:2\"><c xmlns=\"urn:3\"><d xmlns=\"\"/></c></p:b>",
            "<p:e/><f/><p:g xmlns:p=\"urn:2\"/></p:a>"
        )
    );
}

#[test]
fn a_remove_operation_carries_the_property_name() {
    let body = "<D:propertyupdate xmlns:D=\"DAV:\"><D:remove><D:prop><x xmlns=\"urn:x\"/></D:prop></D:remove></D:propertyupdate>";
    let patches = parse_proppatch_request(body.as_bytes()).expect("PROPPATCH");
    assert_eq!(patches[0].action, DavPropertyPatchAction::Remove);
    assert_eq!(
        (patches[0].property.name(), patches[0].property.namespace()),
        ("x", Some("urn:x"))
    );
}

/// Every name in a property list costs its namespace name, repeated names included.
#[test]
fn propfind_bounds_the_namespace_bytes_of_repeated_names() {
    let namespace = "x".repeat(64 * 1024);
    let body = |count: usize| {
        format!(
            "<D:propfind xmlns:D=\"DAV:\" xmlns:p=\"urn:{namespace}\"><D:prop>{}</D:prop></D:propfind>",
            "<p:a/>".repeat(count)
        )
    };
    assert!(parse_propfind_request(body(100).as_bytes()).is_ok());
    assert_eq!(
        parse_propfind_request(body(200).as_bytes()),
        Err(DavXmlError::TooLarge)
    );
}
