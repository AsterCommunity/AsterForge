//! `OpenAPI` rendering of [`CursorPage`]: a primitive cursor and a named one give a
//! self-contained, nullable `next_cursor`, inside the envelope (which renders the page without
//! its generic arguments, as Drive's audit-log lists do) and as a page utoipa composes itself.

#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::{CursorPage, IdCursor};
use crate::response::{ApiResponse, ApiResponseCode};
use serde::Serialize;
use serde_json::{Value, json};
use utoipa::{OpenApi, ToSchema};

#[derive(Serialize, ToSchema)]
struct Item {
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
enum Code {
    #[serde(rename = "success")]
    Success,
}

impl ApiResponseCode for Code {
    fn is_success(&self) -> bool {
        *self == Self::Success
    }
}

// Products register their item types; the cursor needs no registration.
#[derive(OpenApi)]
#[openapi(components(schemas(
    Item,
    ApiResponse<CursorPage<Item, String>, Code>,
    ApiResponse<CursorPage<Item, IdCursor>, Code>,
    CursorPage<Item, String>,
    CursorPage<Item, IdCursor>
)))]
struct Doc;

fn document() -> Value {
    serde_json::to_value(Doc::openapi()).unwrap()
}

/// Every value of `key` in `value`, and every `$ref`.
fn walk(value: &Value, key: &str, values: &mut Vec<Value>, references: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref") {
                references.push(reference.clone());
            }
            if let Some(found) = map.get(key) {
                values.push(found.clone());
            }
            map.values()
                .for_each(|child| walk(child, key, values, references));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|child| walk(child, key, values, references)),
        _ => (),
    }
}

/// Every `$ref` of a document with both kinds of cursor names a component it has.
#[test]
fn every_reference_of_a_cursor_page_resolves() {
    let doc = document();
    let schemas = doc["components"]["schemas"].as_object().unwrap();
    let (mut cursors, mut references) = (Vec::new(), Vec::new());
    walk(&doc, "next_cursor", &mut cursors, &mut references);
    assert!(!references.is_empty(), "the envelope refers to its code");
    for reference in references {
        let name = reference.strip_prefix("#/components/schemas/").unwrap();
        assert!(schemas.contains_key(name), "unresolved {reference}");
    }
}

/// `next_cursor` is the cursor's own schema or `null`, in the envelopes and in the composed pages.
#[test]
fn next_cursor_is_the_cursor_or_null_everywhere() {
    let string = json!([{"type": "string"}, {"type": "null"}]);
    let id = json!([{
        "type": "object",
        "description": "Numeric id cursor for resources sorted by id.",
        "required": ["id"],
        "properties": {"id": {"type": "integer", "format": "int64", "description": "Cursor id."}},
    }, {"type": "null"}]);
    let (mut cursors, mut references) = (Vec::new(), Vec::new());
    walk(&document(), "next_cursor", &mut cursors, &mut references);
    assert_eq!(cursors.len(), 4, "two envelopes, two pages: {cursors:?}");
    for cursor in &cursors {
        assert_eq!(
            cursor["description"], "Cursor that can be sent back to fetch the next page.",
            "{cursor}"
        );
    }
    let one_of = |expected: &Value| {
        cursors
            .iter()
            .filter(|cursor| cursor["oneOf"] == *expected)
            .count()
    };
    assert_eq!((one_of(&string), one_of(&id)), (2, 2), "{cursors:?}");
    let page = CursorPage::new(vec![Item { name: "a".into() }], 1, 1, None::<String>);
    assert_eq!(
        serde_json::to_value(page).unwrap()["next_cursor"],
        Value::Null
    );
}

/// The page's description is the API-facing contract in every composed page: the cursor is not an
/// authorization boundary, with no store-internal text.
#[test]
fn every_page_schema_has_the_api_description() {
    let document = document();
    let schemas = document["components"]["schemas"].as_object().unwrap();
    let pages: Vec<_> = schemas
        .iter()
        .filter(|(name, _)| name.starts_with("CursorPage"))
        .collect();
    assert_eq!(pages.len(), 2, "{:?}", schemas.keys().collect::<Vec<_>>());
    for (name, schema) in pages {
        assert_eq!(
            schema["description"],
            "One page of a cursor listing. Cursor positions are client-supplied and are not an\n\
             authorization boundary: apply tenant and permission filtering in the store query on every\n\
             page.",
            "{name}"
        );
    }
}
