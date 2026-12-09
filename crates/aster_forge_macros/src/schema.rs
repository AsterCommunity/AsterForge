//! The `OpenAPI` schema of a [`str_enum!`](crate::str_enum) declared with `#[schema_cfg(..)]`
//! (feature `utoipa`).

use utoipa::openapi::RefOr;
use utoipa::openapi::schema::{ObjectBuilder, Schema, SchemaType, Type};

/// A string schema whose `enum` lists `values`, described by the type's doc comment `docs` (one
/// entry per literal doc attribute): the schema `#[derive(utoipa::ToSchema)]` writes for an enum of unit
/// variants renamed to those values.
#[must_use]
pub fn string_enum_schema(docs: &[&str], values: &[&'static str]) -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(SchemaType::new(Type::String))
        .enum_values(Some(values.iter().copied()))
        .description(description(docs))
        .into()
}

/// The doc comment as the derive writes it: no description without doc attributes, otherwise
/// each line without trailing whitespace and without the indentation all non-empty lines share,
/// joined with `\n`.
fn description(docs: &[&str]) -> Option<String> {
    if docs.is_empty() {
        return None;
    }
    let lines: Vec<&str> = docs.iter().map(|line| line.trim_end()).collect();
    let indentation = lines
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| line.len() - line.trim_ascii_start().len())
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| line.get(indentation..).unwrap_or_default())
        .collect();
    Some(lines.join("\n"))
}
