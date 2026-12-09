//! A `str_enum!` type as an `OpenAPI` schema through utoipa's own `ToSchema` derive, written
//! inside the macro (#524): `#[schema(rename_all = "snake_case")]` names the values from the
//! variants, and `#[schema(rename = "..")]` covers a value that is not its variant's snake case.
//! The schema's `enum` must equal the declared values (`ALL` through `as_str`); this test is the
//! template the products' fixtures copy.

use serde_json::Value;
use utoipa::{PartialSchema, ToSchema};

str_enum! {
    /// Where a remote node is reached.
    #[derive(ToSchema)]
    #[schema(rename_all = "snake_case")]
    pub(crate) enum Transport {
        /// Plain HTTP.
        Http => "http",
        /// Server-sent events.
        ServerSentEvents => "server_sent_events",
        /// `WebDAV`, whose value is not the variant's snake case (`web_dav`).
        #[schema(rename = "webdav")]
        WebDav => "webdav",
    }
}

/// A schema's `enum` values.
fn schema_values<T: PartialSchema>() -> Vec<String> {
    let schema = serde_json::to_value(T::schema()).expect("the schema serializes");
    let Value::Array(values) = &schema["enum"] else {
        panic!("a string enum schema: {schema}");
    };
    values
        .iter()
        .map(|value| value.as_str().expect("a string value").to_owned())
        .collect()
}

#[test]
fn the_schema_lists_exactly_the_declared_values() {
    let declared: Vec<String> = Transport::ALL
        .iter()
        .map(|transport| transport.as_str().to_owned())
        .collect();
    assert_eq!(schema_values::<Transport>(), declared);
    let serde: Vec<String> = Transport::ALL
        .iter()
        .map(|transport| {
            serde_json::to_value(transport)
                .expect("serializes")
                .to_string()
        })
        .map(|json| json.trim_matches('"').to_owned())
        .collect();
    assert_eq!(serde, declared, "serde writes the declared values too");
}

#[test]
fn the_schema_is_a_string_described_by_the_type_doc_under_the_type_name() {
    let schema = serde_json::to_value(Transport::schema()).expect("the schema serializes");
    assert_eq!(schema["type"], "string");
    assert_eq!(schema["description"], "Where a remote node is reached.");
    assert_eq!(Transport::name(), "Transport");
}

str_enum! {
    /// The exception left out: `WebDav` without its `rename`.
    #[derive(ToSchema)]
    #[schema(rename_all = "snake_case")]
    pub(crate) enum Unrenamed {
        WebDav => "webdav",
    }
}

#[test]
fn a_value_that_is_not_the_variants_snake_case_needs_its_rename() {
    assert_eq!(schema_values::<Unrenamed>(), ["web_dav"]);
    assert_eq!(Unrenamed::ALL, [Unrenamed::WebDav]);
    assert_eq!(
        Unrenamed::WebDav.as_str(),
        "webdav",
        "the declared value, which the schema missed"
    );
}
