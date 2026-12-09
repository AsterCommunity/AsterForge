//! `str_enum!` with `#[schema_cfg(..)]` (feature `utoipa`): the schema and its component name are
//! the ones `#[derive(utoipa::ToSchema)]` writes for the same enum, doc comment included.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::{PartialSchema, ToSchema};

/// The schema's JSON and its component name.
fn schema_of<T: ToSchema>() -> (Value, String) {
    (
        serde_json::to_value(T::schema()).expect("the schema serializes"),
        T::name().into_owned(),
    )
}

/// Asserts that `Generated` (from `str_enum!`) and `Derived` (from the derive) have the same
/// schema, renamed to one component name.
fn assert_same_schema<Generated: ToSchema, Derived: ToSchema>(name: &str) {
    let (generated, generated_name) = schema_of::<Generated>();
    let (derived, derived_name) = schema_of::<Derived>();
    assert_eq!(generated, derived, "{name}");
    assert_eq!(generated_name, name);
    assert_eq!(derived_name, format!("Derived{name}"));
}

mod generated {
    str_enum! {
        #[schema_cfg(all())]
        /// Media family a metadata record describes.
        pub(crate) enum MediaKind {
            /// Image files; this line is not part of the schema.
            Image => "image",
            Audio => "audio",
            LivePhoto => "live-photo",
        }
    }

    str_enum! {
        #[schema_cfg(all())]
        pub(crate) enum Undocumented {
            Only => "only",
        }
    }

    str_enum! {
        #[schema_cfg(all())]
        #[doc = "   Indented first line.  "]
        #[doc = ""]
        #[doc = "     - a deeper list item"]
        #[doc = concat!("   ", "built by concat!")]
        #[derive(PartialOrd)]
        #[doc(alias = "lines")]
        pub(crate) enum Lines {
            First => "first",
        }
    }

    str_enum! {
        #[schema_cfg(all())]
        ///
        #[expect(clippy::empty_docs, reason = "an empty doc comment is the case under test")]
        pub(crate) enum EmptyDoc {
            Only => "only",
        }
    }

    /// An outer macro that forwards the attributes as tokens: the doc comment reaches the schema.
    macro_rules! forward_tokens {
        ($(#[$($attribute:tt)*])* $name:ident) => {
            str_enum! {
                #[schema_cfg(all())]
                $(#[$($attribute)*])*
                pub(crate) enum $name {
                    Only => "only",
                }
            }
        };
    }

    forward_tokens! {
        /// Forwarded as tokens.
        ForwardedTokens
    }

    /// An outer macro that forwards the attributes as `meta` fragments, which `macro_rules!` cannot
    /// look into: the doc comment is not part of the schema (a documented limit).
    macro_rules! forward_meta {
        ($(#[$attribute:meta])* $name:ident) => {
            str_enum! {
                #[schema_cfg(all())]
                $(#[$attribute])*
                pub(crate) enum $name {
                    Only => "only",
                }
            }
        };
    }

    forward_meta! {
        /// Forwarded as meta.
        ForwardedMeta
    }

    str_enum! {
        #[schema_cfg(any())]
        /// The predicate is false: no schema.
        pub(crate) enum Disabled {
            Only => "only",
        }
    }
}

/// A deprecated type: the derive and `str_enum!` both use it in the code they generate, which
/// warns (as for any deprecated type with a derive).
#[expect(deprecated, reason = "a deprecated type is the case under test")]
mod retired {
    use super::{Deserialize, Serialize, ToSchema};

    str_enum! {
        #[schema_cfg(all())]
        /// Replaced by another kind.
        #[deprecated = "use another kind"]
        pub(crate) enum Retired {
            Only => "only",
        }
    }

    /// Replaced by another kind.
    #[deprecated = "use another kind"]
    #[derive(Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum DerivedRetired {
        Only,
    }

    #[test]
    fn a_deprecated_type_has_a_deprecated_schema() {
        super::assert_same_schema::<Retired, DerivedRetired>("Retired");
        assert_eq!(super::schema_of::<Retired>().0["deprecated"], true);
        assert_eq!(Retired::ALL, [Retired::Only]);
    }
}

mod derived {
    use super::{Deserialize, Serialize, ToSchema};

    /// Media family a metadata record describes.
    #[derive(Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "kebab-case")]
    pub(crate) enum DerivedMediaKind {
        /// Image files; this line is not part of the schema.
        Image,
        Audio,
        LivePhoto,
    }

    #[derive(Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum DerivedUndocumented {
        Only,
    }

    #[doc = "   Indented first line.  "]
    #[doc = ""]
    #[doc = "     - a deeper list item"]
    #[doc = concat!("   ", "built by concat!")]
    #[doc(alias = "lines")]
    #[derive(Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum DerivedLines {
        First,
    }

    ///
    #[expect(
        clippy::empty_docs,
        reason = "an empty doc comment is the case under test"
    )]
    #[derive(Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum DerivedEmptyDoc {
        Only,
    }
}

#[test]
fn the_schema_is_the_derived_one() {
    assert_same_schema::<generated::MediaKind, derived::DerivedMediaKind>("MediaKind");
    assert_same_schema::<generated::Undocumented, derived::DerivedUndocumented>("Undocumented");
    assert_same_schema::<generated::EmptyDoc, derived::DerivedEmptyDoc>("EmptyDoc");
}

#[test]
fn the_values_and_the_description_are_as_declared() {
    let (schema, _) = schema_of::<generated::MediaKind>();
    assert_eq!(
        schema,
        serde_json::json!({
            "type": "string",
            "description": "Media family a metadata record describes.",
            "enum": ["image", "audio", "live-photo"],
        })
    );
    let (undocumented, _) = schema_of::<generated::Undocumented>();
    assert_eq!(
        undocumented,
        serde_json::json!({ "type": "string", "enum": ["only"] })
    );
}

#[test]
fn attributes_forwarded_as_tokens_keep_the_description_and_meta_loses_it() {
    assert_eq!(
        schema_of::<generated::ForwardedTokens>().0["description"],
        "Forwarded as tokens."
    );
    assert_eq!(
        schema_of::<generated::ForwardedMeta>().0.get("description"),
        None
    );
    assert_eq!(generated::ForwardedTokens::ALL.len(), 1);
    assert_eq!(generated::ForwardedMeta::ALL.len(), 1);
}

#[test]
fn doc_lines_lose_their_shared_indentation_and_trailing_space() {
    let (schema, _) = schema_of::<generated::Lines>();
    assert_eq!(
        schema["description"], "Indented first line.\n\n  - a deeper list item",
        "a doc attribute that is not a string literal is not read, as by the derive"
    );
    let (derived, _) = schema_of::<derived::DerivedLines>();
    assert_eq!(schema, derived);
}

// `schema_cfg` is the caller's predicate. With `any()` (false) the macro emits no impl, so this
// one does not conflict; were the impls emitted regardless, this file would not compile.
impl PartialSchema for generated::Disabled {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new().into()
    }
}

impl ToSchema for generated::Disabled {
    fn name() -> std::borrow::Cow<'static, str> {
        "Hand-written".into()
    }
}

#[test]
fn a_false_predicate_leaves_the_type_without_a_schema() {
    assert_eq!(schema_of::<generated::Disabled>().1, "Hand-written");
    assert_eq!(generated::Disabled::ALL, [generated::Disabled::Only]);
}

#[test]
fn the_rest_of_str_enum_is_unchanged() {
    assert_eq!(generated::MediaKind::ALL.len(), 3);
    assert_eq!(
        generated::Undocumented::ALL,
        [generated::Undocumented::Only]
    );
    assert_eq!(generated::Lines::ALL, [generated::Lines::First]);
    assert_eq!(generated::EmptyDoc::ALL, [generated::EmptyDoc::Only]);
    assert_eq!("live-photo".parse(), Ok(generated::MediaKind::LivePhoto));
}
