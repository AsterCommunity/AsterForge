//! Generated elements in many lexical forms, with `roxmltree` as the reference reader.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::fmt::Write as _;

use proptest::prelude::*;
use proptest::sample::select;

use aster_forge_xml::{BorrowedDocument, XmlFragment, XmlSafetyPolicy};

use super::first_child;

const OUTER: &str = " xmlns=\"urn:d\" xmlns:a=\"urn:a\" xmlns:b=\"urn:b\" xml:lang=\"en\"";

#[derive(Clone, Debug)]
struct Element {
    name: &'static str,
    /// Which of the four declarations, two plain attributes and `xml:lang` the start tag has.
    attributes: u8,
    value: Vec<&'static str>,
    quote: char,
    content: Vec<Node>,
}

#[derive(Clone, Debug)]
enum Node {
    /// Character data, a CDATA section, a comment or a processing instruction, as written.
    Piece(&'static str),
    Element(Element),
}

/// A lone CR is left to `character_data_is_kept`: roxmltree 0.21 keeps it as a CR before a reference,
/// where XML 1.0 §2.11 asks for a line feed.
fn piece() -> impl Strategy<Value = Node> {
    select(vec![
        "x",
        " ",
        "\t",
        "\n",
        "\r\n",
        "]",
        "]]",
        ">",
        "'",
        "\"",
        "中",
        "&amp;",
        "&lt;",
        "&gt;",
        "&quot;",
        "&#13;",
        "&#93;",
        "&#x9;",
        "a:",
        "(b:",
        "<!---->",
        "<!--]]>-->",
        "<?i?>",
        "<![CDATA[]]>",
        "<![CDATA[ <&> ]]>",
        "<![CDATA[]]]]>",
    ])
    .prop_map(Node::Piece)
}

fn element() -> impl Strategy<Value = Element> {
    let parts = || {
        (
            select(vec!["e", "a:e", "b:e"]),
            any::<u8>(),
            prop::collection::vec(
                select(vec![
                    "x", " ", "\t", "\r\n", "&#9;", "&#10;", "&#13;", "&amp;", "&lt;", ">",
                    "&#34;", "&#39;", "&quot;", "&apos;", "'", "\"", "a:x",
                ]),
                0..8,
            ),
            select(vec!['\'', '"']),
        )
    };
    let leaf = (parts(), prop::collection::vec(piece(), 0..8));
    leaf.prop_map(|((name, attributes, value, quote), content)| Element {
        name,
        attributes,
        value,
        quote,
        content,
    })
    .prop_recursive(3, 48, 6, move |child| {
        let node = prop_oneof![2 => piece(), 1 => child.prop_map(Node::Element)];
        (parts(), prop::collection::vec(node, 0..8)).prop_map(
            |((name, attributes, value, quote), content)| Element {
                name,
                attributes,
                value,
                quote,
                content,
            },
        )
    })
}

fn render(element: &Element, output: &mut String) {
    let has = |bit: u8| element.attributes & (1 << bit) != 0;
    let quote = element.quote;
    let mut value = String::new();
    for piece in &element.value {
        // A value cannot contain its own quote.
        if !piece.starts_with(quote) {
            value.push_str(piece);
        }
    }
    let _ = write!(output, "<{}", element.name);
    for (bit, attribute) in [
        (0, if has(7) { "xmlns=''" } else { "xmlns='urn:d2'" }),
        (1, "xmlns:a='urn:a2'"),
        (2, "xmlns:b='urn:b2'"),
    ] {
        if has(bit) {
            let _ = write!(output, " {attribute}");
        }
    }
    for (bit, name) in [(3, "k"), (4, "a:k"), (5, "b:k"), (6, "xml:lang")] {
        if has(bit) {
            let _ = write!(output, " {name}={quote}{value}{quote}");
        }
    }
    if element.content.is_empty() && has(7) {
        output.push_str("/>");
        return;
    }
    output.push('>');
    for node in &element.content {
        match node {
            // A literal `]]>` is not well-formed.
            Node::Piece(">") if output.ends_with("]]") => output.push_str("&gt;"),
            Node::Piece(piece) => output.push_str(piece),
            Node::Element(child) => render(child, output),
        }
    }
    let _ = write!(output, "</{}>", element.name);
}

/// What RFC 4918 §4.3 keeps of an element: names, attributes, and character data in its place.
fn describe(node: roxmltree::Node<'_, '_>, output: &mut Vec<String>) {
    let name = |namespace: Option<&str>, name: &str| {
        // roxmltree reports `xmlns=""` as an empty namespace name.
        format!("{{{}}}{name}", namespace.unwrap_or(""))
    };
    output.push(name(node.tag_name().namespace(), node.tag_name().name()));
    let mut attributes = node
        .attributes()
        .map(|attribute| {
            format!(
                "@{}={:?}",
                name(attribute.namespace(), attribute.name()),
                attribute.value()
            )
        })
        .collect::<Vec<_>>();
    attributes.sort();
    output.append(&mut attributes);
    let mut text = String::new();
    for child in node.children() {
        if child.is_text() {
            text.push_str(child.text().unwrap_or_default());
        } else if child.is_element() {
            output.push(format!("{:?}", std::mem::take(&mut text)));
            describe(child, output);
        }
    }
    output.push(format!("{text:?}"));
    output.push("/".to_owned());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn fragments_keep_the_element_and_never_grow(element in element()) {
        let mut source = String::new();
        render(&element, &mut source);
        // `first_child` checks that every constructor agrees and that the text reads back as is.
        let fragment = first_child(&format!("<r{OUTER}>{source}</r>"));
        // No generated element writes these itself, so they are what the root took over.
        let added = [" xmlns=\"urn:d\"", " xmlns:a=\"urn:a\"", " xmlns:b=\"urn:b\"", " xml:lang=\"en\""]
            .iter()
            .filter(|declaration| fragment.as_str().contains(**declaration))
            .map(|declaration| declaration.len())
            .sum::<usize>();
        prop_assert!(fragment.as_str().len() <= source.len() + added);
        // An element that uses nothing from outside does not grow at all.
        let alone = first_child(&format!("<r>{}</r>", fragment.as_str()));
        prop_assert_eq!(alone.as_str(), fragment.as_str());

        let document = format!("<r{OUTER}>{source}</r>");
        let expected = roxmltree::Document::parse(&document).expect("generated document");
        let actual = roxmltree::Document::parse(fragment.as_str()).expect("fragment");
        let (mut expected_items, mut actual_items) = (Vec::new(), Vec::new());
        describe(
            expected.root_element().first_element_child().expect("element"),
            &mut expected_items,
        );
        describe(actual.root_element(), &mut actual_items);
        // The root of the fragment carries the inherited `xml:lang`.
        let language = "@{http://www.w3.org/XML/1998/namespace}lang=";
        if !expected_items.get(1..).unwrap_or_default().iter()
            .take_while(|item| item.starts_with('@'))
            .any(|item| item.starts_with(language))
        {
            let inherited = actual_items.iter().position(|item| item.starts_with(language));
            prop_assert_eq!(
                inherited.map(|index| actual_items.remove(index)),
                Some(format!("{language}\"en\""))
            );
        }
        prop_assert_eq!(actual_items, expected_items);
    }

    /// A policy accepts the element if and only if it accepts the stored text of the fragment.
    #[test]
    fn from_element_and_from_stored_apply_the_same_limits(
        element in element(),
        (bytes, depth, elements) in (1usize..200, 1usize..5, 1usize..12),
        (attributes, text, events, bindings) in (1usize..9, 1usize..60, 1usize..60, 1usize..8),
    ) {
        let mut source = String::new();
        render(&element, &mut source);
        let source = format!("<r{OUTER}>{source}</r>");
        let document = BorrowedDocument::parse(source.as_bytes()).expect("generated document");
        let element = document.root().child_elements().next().expect("element");
        let wide = XmlSafetyPolicy::untrusted();
        let fragment = XmlFragment::from_element(element, wide).expect("fragment");
        // Each limit alone, so that one does not hide another, and then all of them.
        let all = XmlSafetyPolicy {
            max_input_bytes: bytes,
            max_depth: depth,
            max_elements: elements,
            max_attributes_per_element: attributes,
            max_text_bytes: text,
            max_events: events,
            max_namespace_bindings: bindings,
        };
        for policy in [
            XmlSafetyPolicy { max_input_bytes: bytes, ..wide },
            XmlSafetyPolicy { max_depth: depth, ..wide },
            XmlSafetyPolicy { max_elements: elements, ..wide },
            XmlSafetyPolicy { max_attributes_per_element: attributes, ..wide },
            XmlSafetyPolicy { max_text_bytes: text, ..wide },
            XmlSafetyPolicy { max_events: events, ..wide },
            XmlSafetyPolicy { max_namespace_bindings: bindings, ..wide },
            all,
        ] {
            let taken = XmlFragment::from_element(element, policy);
            let stored = XmlFragment::from_stored(fragment.as_str().as_bytes(), policy);
            prop_assert_eq!(taken.ok(), stored.ok(), "{:?}", policy);
        }
    }
}
