//! Product-neutral declarative macros for string-valued enums.
//!
//! - [`wire_enum!`]: an **open** set (a protocol value): an unknown string is kept as
//!   `Unknown(String)` and written back unchanged.
//! - [`str_enum!`]: a **closed** set (a setting, a stored column, a CLI argument): an unknown
//!   string is refused with a [`StrEnumError`].
//!
//! Both take the same declaration. Consumers own variant names, values, and all execution policy.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

/// Declare a string-valued protocol enum with lossless unknown-value handling.
///
/// Generates `Debug`, `Clone`, `PartialEq`, `Eq`, `Hash`, Serde serialization,
/// deserialization, and owned `String` conversions. Consumers must directly depend
/// on `serde` with its `derive` feature. Known values are exact and case-sensitive;
/// unknown strings are retained, including empty strings. Only string inputs deserialize.
/// `Unknown` is reserved, at least one known variant is required, and wire values must
/// be unique. This macro does not decide whether a value is executable or successful.
///
/// ```
/// use aster_forge_macros::wire_enum;
/// wire_enum! {
///     /// Product-defined wire state.
///     pub enum Status {
///         /// Ready to run.
///         Ready => "ready",
///     }
/// }
/// assert_eq!(Status::from(String::from("ready")), Status::Ready);
/// assert_eq!(Status::from(String::from("future")), Status::Unknown("future".into()));
/// assert_eq!(serde_json::to_string(&Status::Ready)?, "\"ready\"");
/// # Ok::<(), serde_json::Error>(())
/// ```
///
/// Duplicate wire values are compile errors:
///
/// ```compile_fail
/// aster_forge_macros::wire_enum! {
///     enum Duplicate { First => "same", Second => "same" }
/// }
/// ```
///
/// `Unknown` is reserved:
///
/// ```compile_fail
/// aster_forge_macros::wire_enum! {
///     enum Reserved { Unknown => "unknown" }
/// }
/// ```
///
/// Empty known-variant sets are rejected:
///
/// ```compile_fail
/// aster_forge_macros::wire_enum! { enum Empty {} }
/// ```
#[macro_export]
macro_rules! wire_enum {
    (
        $(#[$meta:meta])* $visibility:vis enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident => $wire:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(
            ::core::fmt::Debug,
            ::core::clone::Clone,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::hash::Hash,
            ::serde::Serialize,
            ::serde::Deserialize,
        )]
        #[serde(from = "::std::string::String", into = "::std::string::String")]
        $visibility enum $name {
            $($(#[$variant_meta])* $variant,)+
            /// Unrecognized wire string, retained verbatim.
            Unknown(::std::string::String),
        }

        impl ::core::convert::From<::std::string::String> for $name {
            fn from(value: ::std::string::String) -> Self {
                #[deny(unreachable_patterns)]
                match value.as_str() {
                    $($wire => Self::$variant,)+
                    _ => Self::Unknown(value),
                }
            }
        }

        impl ::core::convert::From<$name> for ::std::string::String {
            fn from(value: $name) -> Self {
                match value {
                    $($name::$variant => ::std::string::String::from($wire),)+
                    $name::Unknown(value) => value,
                }
            }
        }
    };
}

/// A string that is not one of a [`str_enum!`] type's values.
///
/// `Display` names the type and lists the allowed values; it never contains the refused string,
/// which may be user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrEnumError {
    type_name: &'static str,
    allowed: &'static [&'static str],
}

impl StrEnumError {
    /// The refusal of a value of the type `type_name`, whose values are `allowed`. Called by the
    /// code [`str_enum!`] generates.
    #[doc(hidden)]
    #[must_use]
    pub const fn __new(type_name: &'static str, allowed: &'static [&'static str]) -> Self {
        Self { type_name, allowed }
    }

    /// The refusing type's name, as declared.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        self.type_name
    }

    /// The values the type accepts, in declaration order.
    #[must_use]
    pub const fn allowed(&self) -> &'static [&'static str] {
        self.allowed
    }
}

impl core::fmt::Display for StrEnumError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "{} must be one of: ", self.type_name)?;
        for (index, value) in self.allowed.iter().enumerate() {
            if index > 0 {
                formatter.write_str(", ")?;
            }
            formatter.write_str(value)?;
        }
        Ok(())
    }
}

impl std::error::Error for StrEnumError {}

/// Declare a string-valued enum that is a **closed** set: every value is listed, and any other
/// string is refused.
///
/// Use it for a setting, a stored column or a CLI argument, where an unknown value is a mistake to
/// refuse (a typo, a value from a newer version). For a protocol value that must survive an
/// unknown string, use [`wire_enum!`], which takes the same declaration.
///
/// Generates `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq` and `Hash`, and:
///
/// - `as_str(self) -> &'static str` and `Display`, which write the value;
/// - `FromStr`, an exact, case-sensitive match (no trimming); anything else is a
///   [`StrEnumError`] that names the type and lists the values, never the input;
/// - `ALL: &[Self]`, every variant in declaration order;
/// - Serde `Serialize` and `Deserialize` as the value's string, through `as_str` and `FromStr`.
///   A string that is not a value is refused with the [`StrEnumError`] text; a non-string input
///   gets the deserializer's own type error, which may show it (`serde_json` writes
///   ``invalid type: integer `1` ``). Consumers depend directly on `serde` (the `derive` feature
///   is not needed).
///
/// `as_str` and `ALL` take the enum's visibility. Values are written out: there is no renaming
/// from variant names.
///
/// ```
/// use aster_forge_macros::{StrEnumError, str_enum};
///
/// str_enum! {
///     /// How an upload resolves a name conflict.
///     pub enum ConflictPolicy {
///         /// Keep both, renaming the new one.
///         Rename => "rename",
///         /// Replace the existing one.
///         Overwrite => "overwrite",
///     }
/// }
///
/// assert_eq!("overwrite".parse::<ConflictPolicy>()?, ConflictPolicy::Overwrite);
/// assert_eq!(ConflictPolicy::Rename.to_string(), "rename");
/// assert_eq!(ConflictPolicy::ALL, [ConflictPolicy::Rename, ConflictPolicy::Overwrite]);
///
/// let refused = "Overwrite ".parse::<ConflictPolicy>().unwrap_err();
/// assert_eq!(refused.to_string(), "ConflictPolicy must be one of: rename, overwrite");
/// assert_eq!(refused.allowed(), ["rename", "overwrite"]);
/// assert_eq!(serde_json::to_string(&ConflictPolicy::Rename)?, "\"rename\"");
/// assert!(serde_json::from_str::<ConflictPolicy>("\"skip\"").is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// A value listed twice does not compile:
///
/// ```compile_fail
/// aster_forge_macros::str_enum! {
///     enum Duplicate { First => "same", Second => "same" }
/// }
/// ```
///
/// Nor does an empty value:
///
/// ```compile_fail,E0080
/// aster_forge_macros::str_enum! {
///     enum Blank { Nothing => "" }
/// }
/// ```
///
/// Nor an empty set:
///
/// ```compile_fail
/// aster_forge_macros::str_enum! { enum Empty {} }
/// ```
///
/// # Stored columns and API schemas
///
/// Two opt-ins, written first, before the type's own attributes and doc comment, generate the
/// sea-orm and utoipa parts from the same values, so a value is written once:
///
/// - `#[sea_orm(..)]` (feature `sea-orm`): sea-orm's `EnumIter` and `DeriveActiveEnum`, the
///   attribute as written (`rs_type = "String"` and the column's `db_type`), and each value as
///   its variant's `string_value`. `DeriveActiveEnum`'s expansion names `sea_orm` and the column
///   type unqualified, so the consumer depends on sea-orm and imports
///   `sea_orm::entity::prelude::*`.
/// - `#[schema_cfg(<predicate>)]` (feature `utoipa`): utoipa's `PartialSchema` and `ToSchema`
///   behind `#[cfg(<predicate>)]`, evaluated in the consumer (`all(debug_assertions, feature =
///   "openapi")`, or `all()` for always). The schema is the one `#[derive(ToSchema)]` writes for
///   the same enum: a string listing the values, described by the type's doc comment (literal
///   doc lines; variant docs are not part of it), deprecated when the type is `#[deprecated]`,
///   under the type's name. The consumer needs no utoipa dependency of its own for it.
///   Without the feature, the error is behind the same predicate, so a product can enable the
///   feature from its own: `openapi = ["aster_forge_macros/utoipa"]`.
///
/// A macro of the consumer's that wraps `str_enum!` forwards the attributes as tokens,
/// `$(#[$($attribute:tt)*])*`: a `$attribute:meta` fragment cannot be looked into, so its doc
/// comment would not reach the schema.
///
#[cfg_attr(all(feature = "sea-orm", feature = "utoipa"), doc = "```")]
#[cfg_attr(not(all(feature = "sea-orm", feature = "utoipa")), doc = "```ignore")]
/// use sea_orm::entity::prelude::*;
/// use utoipa::PartialSchema;
///
/// aster_forge_macros::str_enum! {
///     #[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
///     #[schema_cfg(all())]
///     /// Media family a metadata record describes.
///     pub enum MediaMetadataKind {
///         Image => "image",
///         Audio => "audio",
///         Video => "video",
///     }
/// }
///
/// assert_eq!(MediaMetadataKind::Video.to_value(), "video");
/// assert_eq!(
///     serde_json::to_value(MediaMetadataKind::schema())?["enum"],
///     serde_json::json!(["image", "audio", "video"])
/// );
/// # Ok::<(), serde_json::Error>(())
/// ```
///
/// Without its feature, an opt-in does not compile; the error names the feature:
///
#[cfg_attr(not(feature = "sea-orm"), doc = "```compile_fail")]
#[cfg_attr(feature = "sea-orm", doc = "```ignore")]
/// aster_forge_macros::str_enum! {
///     #[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
///     enum Stored { Only => "only" }
/// }
/// ```
///
#[cfg_attr(not(feature = "utoipa"), doc = "```compile_fail")]
#[cfg_attr(feature = "utoipa", doc = "```ignore")]
/// aster_forge_macros::str_enum! {
///     #[schema_cfg(all())]
///     enum Documented { Only => "only" }
/// }
/// ```
///
/// The schema's error follows its predicate: a false one (a product's `openapi` feature off)
/// builds without the feature.
///
#[cfg_attr(not(feature = "utoipa"), doc = "```")]
#[cfg_attr(feature = "utoipa", doc = "```ignore")]
/// aster_forge_macros::str_enum! {
///     #[schema_cfg(any())]
///     enum Undocumented { Only => "only" }
/// }
/// assert_eq!(Undocumented::Only.as_str(), "only");
/// ```
#[macro_export]
macro_rules! str_enum {
    (#[sea_orm($($sea_orm:tt)*)] #[schema_cfg($($schema_cfg:tt)*)] $($declaration:tt)*) => {
        $crate::__str_enum_sea_orm! { [$($sea_orm)*] $($declaration)* }
        $crate::__str_enum_schema! { [$($schema_cfg)*] $($declaration)* }
        $crate::__str_enum_impls! { $($declaration)* }
    };
    (#[schema_cfg($($schema_cfg:tt)*)] #[sea_orm($($sea_orm:tt)*)] $($declaration:tt)*) => {
        $crate::__str_enum_sea_orm! { [$($sea_orm)*] $($declaration)* }
        $crate::__str_enum_schema! { [$($schema_cfg)*] $($declaration)* }
        $crate::__str_enum_impls! { $($declaration)* }
    };
    (#[sea_orm($($sea_orm:tt)*)] $($declaration:tt)*) => {
        $crate::__str_enum_sea_orm! { [$($sea_orm)*] $($declaration)* }
        $crate::__str_enum_impls! { $($declaration)* }
    };
    (#[schema_cfg($($schema_cfg:tt)*)] $($declaration:tt)*) => {
        $crate::__str_enum_definition! { $($declaration)* }
        $crate::__str_enum_schema! { [$($schema_cfg)*] $($declaration)* }
        $crate::__str_enum_impls! { $($declaration)* }
    };
    ($($declaration:tt)*) => {
        $crate::__str_enum_definition! { $($declaration)* }
        $crate::__str_enum_impls! { $($declaration)* }
    };
}

/// The enum a [`str_enum!`] declares, without the sea-orm opt-in.
#[doc(hidden)]
#[macro_export]
macro_rules! __str_enum_definition {
    (
        $(#[$($attribute:tt)*])* $visibility:vis enum $name:ident {
            $($(#[$($variant_attribute:tt)*])* $variant:ident => $value:literal),+ $(,)?
        }
    ) => {
        $(#[$($attribute)*])*
        #[derive(
            ::core::fmt::Debug,
            ::core::clone::Clone,
            ::core::marker::Copy,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::hash::Hash,
        )]
        $visibility enum $name {
            $($(#[$($variant_attribute)*])* $variant,)+
        }
    };
}

/// The enum a [`str_enum!`] declares with `#[sea_orm(..)]`: sea-orm's `EnumIter` and
/// `DeriveActiveEnum`, the caller's `#[sea_orm(..)]`, and each value as its `string_value`.
#[cfg(feature = "sea-orm")]
#[doc(hidden)]
#[macro_export]
macro_rules! __str_enum_sea_orm {
    (
        [$($sea_orm:tt)*]
        $(#[$($attribute:tt)*])* $visibility:vis enum $name:ident {
            $($(#[$($variant_attribute:tt)*])* $variant:ident => $value:literal),+ $(,)?
        }
    ) => {
        #[derive(
            ::core::fmt::Debug,
            ::core::clone::Clone,
            ::core::marker::Copy,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::hash::Hash,
            $crate::__private::sea_orm::EnumIter,
            $crate::__private::sea_orm::DeriveActiveEnum,
        )]
        #[sea_orm($($sea_orm)*)]
        $(#[$($attribute)*])*
        $visibility enum $name {
            $($(#[$($variant_attribute)*])* #[sea_orm(string_value = $value)] $variant,)+
        }
    };
}

/// Without the `sea-orm` feature: the enum, and an error naming the feature.
#[cfg(not(feature = "sea-orm"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __str_enum_sea_orm {
    ([$($sea_orm:tt)*] $($declaration:tt)*) => {
        ::core::compile_error!(
            "str_enum!'s #[sea_orm(..)] needs the `sea-orm` feature of aster_forge_macros"
        );
        $crate::__str_enum_definition! { $($declaration)* }
    };
}

/// `utoipa`'s `PartialSchema` and `ToSchema` for a [`str_enum!`] declared with
/// `#[schema_cfg(..)]`, behind the caller's predicate: a string schema listing the values, with
/// the type's doc comment as its description, as `#[derive(ToSchema)]` writes it.
#[cfg(feature = "utoipa")]
#[doc(hidden)]
#[macro_export]
macro_rules! __str_enum_schema {
    (
        [$($schema_cfg:tt)*]
        $(#[$($attribute:tt)*])* $visibility:vis enum $name:ident {
            $($(#[$($variant_attribute:tt)*])* $variant:ident => $value:literal),+ $(,)?
        }
    ) => {
        #[cfg($($schema_cfg)*)]
        impl $crate::__private::utoipa::PartialSchema for $name {
            fn schema() -> $crate::__private::utoipa::openapi::RefOr<
                $crate::__private::utoipa::openapi::schema::Schema,
            > {
                $crate::__private::string_enum_schema(
                    &[$($crate::__str_enum_schema_attribute!($($attribute)*)),*],
                    &[$($value),+],
                )
            }
        }

        #[cfg($($schema_cfg)*)]
        impl $crate::__private::utoipa::ToSchema for $name {
            fn name() -> ::std::borrow::Cow<'static, ::core::primitive::str> {
                ::std::borrow::Cow::Borrowed(::core::stringify!($name))
            }
        }
    };
}

/// Without the `utoipa` feature: an error naming the feature, behind the caller's predicate, so
/// a build whose predicate is false (a product's `openapi` feature off) needs no utoipa at all.
#[cfg(not(feature = "utoipa"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __str_enum_schema {
    ([$($schema_cfg:tt)*] $($declaration:tt)*) => {
        #[cfg($($schema_cfg)*)]
        ::core::compile_error!(
            "str_enum!'s #[schema_cfg(..)] needs the `utoipa` feature of aster_forge_macros"
        );
    };
}

/// What one of a [`str_enum!`]'s attributes means to its schema: a literal doc line, the
/// type's deprecation, or nothing. One expansion per attribute, so no recursion limit applies.
#[cfg(feature = "utoipa")]
#[doc(hidden)]
#[macro_export]
macro_rules! __str_enum_schema_attribute {
    (doc = $line:literal) => {
        $crate::__private::SchemaAttribute::Doc($line)
    };
    (deprecated $($deprecation:tt)*) => {
        $crate::__private::SchemaAttribute::Deprecated
    };
    ($($other:tt)*) => {
        $crate::__private::SchemaAttribute::Other
    };
}

/// What every [`str_enum!`] generates besides the enum: the value checks, `ALL`, `as_str`,
/// `Display`, `FromStr` and serde.
#[doc(hidden)]
#[macro_export]
macro_rules! __str_enum_impls {
    (
        $(#[$($attribute:tt)*])* $visibility:vis enum $name:ident {
            $($(#[$($variant_attribute:tt)*])* $variant:ident => $value:literal),+ $(,)?
        }
    ) => {
        const _: () = {
            $(
                ::core::assert!(
                    !$value.is_empty(),
                    ::core::concat!(
                        "str_enum! value of ",
                        ::core::stringify!($name),
                        "::",
                        ::core::stringify!($variant),
                        " is empty"
                    )
                );
            )+
        };

        impl $name {
            /// Every value, in declaration order.
            $visibility const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// The value, as it is written and stored.
            #[must_use]
            $visibility const fn as_str(self) -> &'static ::core::primitive::str {
                match self {
                    $(Self::$variant => $value,)+
                }
            }
        }

        impl ::core::fmt::Display for $name {
            fn fmt(&self, formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                formatter.write_str(Self::as_str(*self))
            }
        }

        impl ::core::str::FromStr for $name {
            type Err = $crate::StrEnumError;

            fn from_str(value: &::core::primitive::str) -> ::core::result::Result<Self, Self::Err> {
                #[deny(unreachable_patterns)]
                match value {
                    $($value => ::core::result::Result::Ok(Self::$variant),)+
                    _ => ::core::result::Result::Err($crate::StrEnumError::__new(
                        ::core::stringify!($name),
                        &[$($value),+],
                    )),
                }
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> ::core::result::Result<S::Ok, S::Error>
            where
                S: ::serde::Serializer,
            {
                serializer.serialize_str(Self::as_str(*self))
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> ::core::result::Result<Self, D::Error>
            where
                D: ::serde::Deserializer<'de>,
            {
                let value = <::std::string::String as ::serde::Deserialize<'de>>::deserialize(
                    deserializer,
                )?;
                <Self as ::core::str::FromStr>::from_str(&value)
                    .map_err(<D::Error as ::serde::de::Error>::custom)
            }
        }
    };
}

#[cfg(feature = "utoipa")]
mod schema;

/// What the code [`str_enum!`] generates names: the optional dependencies, so their versions are
/// Forge's, and the schema builder. Not an API.
#[doc(hidden)]
pub mod __private {
    #[cfg(feature = "utoipa")]
    pub use crate::schema::{SchemaAttribute, string_enum_schema};
    #[cfg(feature = "sea-orm")]
    pub use sea_orm;
    #[cfg(feature = "utoipa")]
    pub use utoipa;
}

#[cfg(test)]
mod tests;
