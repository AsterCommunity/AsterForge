//! A `str_enum!` type as an `OpenAPI` schema through utoipa's own `ToSchema` derive, written by
//! the caller inside the macro (#524). The derive reads the `#[serde(rename = "..")]` that
//! `str_enum!` generates from each value, so the schema's `enum` is the declared values, also
//! where a value is not its variant's snake case. This test is the template the products'
//! fixtures copy.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use serde_json::Value;
use utoipa::{PartialSchema, ToSchema};

str_enum! {
    /// Where a remote node is reached.
    #[derive(ToSchema)]
    pub(crate) enum Transport {
        /// Plain HTTP.
        Http => "http",
        /// Server-sent events, a value with a separator.
        ServerSentEvents => "server-sent-events",
        /// `WebDAV`, whose value is not the variant's snake case (`web_dav`).
        WebDav => "webdav",
        /// A value nothing like the variant's name.
        Rocket => "🚀",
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
    let declared: Vec<&str> = Transport::ALL.iter().map(|value| value.as_str()).collect();
    assert_eq!(schema_values::<Transport>(), declared);
}

#[test]
fn the_schema_is_a_string_described_by_the_type_doc_under_the_type_name() {
    let schema = serde_json::to_value(Transport::schema()).expect("the schema serializes");
    assert_eq!(schema["type"], "string");
    assert_eq!(schema["description"], "Where a remote node is reached.");
    assert_eq!(Transport::name(), "Transport");
}

str_enum! {
    /// The products' form: the derive behind their feature.
    #[cfg_attr(all(), derive(ToSchema))]
    pub(crate) enum Gated {
        WebDav => "webdav",
    }
}

/// A product macro that wraps `str_enum!` and forwards each value as a token.
macro_rules! forward_tokens {
    ($name:ident { $($variant:ident => $value:tt),+ }) => {
        str_enum! {
            #[derive(ToSchema)]
            pub(crate) enum $name { $($variant => $value),+ }
        }
    };
}

forward_tokens!(ForwardedTokens { WebDav => "webdav" });

/// The same macro forwarding each value as a `literal` fragment: utoipa cannot see it and lists
/// the variant names. The trap the docs warn about, and the products' fixtures catch.
macro_rules! forward_literal {
    ($name:ident { $($variant:ident => $value:literal),+ }) => {
        str_enum! {
            #[derive(ToSchema)]
            pub(crate) enum $name { $($variant => $value),+ }
        }
    };
}

forward_literal!(ForwardedLiteral { WebDav => "webdav" });

#[test]
fn the_cfg_attr_form_and_token_forwarding_keep_the_values() {
    assert_eq!(schema_values::<Gated>(), ["webdav"]);
    assert_eq!(schema_values::<ForwardedTokens>(), ["webdav"]);
    assert_eq!(Gated::ALL, [Gated::WebDav]);
    assert_eq!(ForwardedTokens::ALL, [ForwardedTokens::WebDav]);
}

#[test]
fn literal_forwarding_loses_the_values_in_the_schema_only() {
    assert_eq!(schema_values::<ForwardedLiteral>(), ["WebDav"]);
    assert_eq!(ForwardedLiteral::ALL, [ForwardedLiteral::WebDav]);
    assert_eq!(ForwardedLiteral::WebDav.as_str(), "webdav");
    assert_eq!(
        serde_json::to_value(ForwardedLiteral::WebDav).unwrap(),
        serde_json::json!("webdav")
    );
}
