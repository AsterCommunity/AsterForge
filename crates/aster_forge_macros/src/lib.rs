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
/// `str_enum!` forwards the type's and the variants' attributes, so sea-orm and utoipa come from
/// their own derives, written inside the macro, and `str_enum!` itself depends on neither (#524):
///
/// - **A column:** sea-orm's `DeriveValueType` with `value_type = "String"` reads and writes the
///   value through `FromStr` and `Display`, so it stores exactly the declared values and refuses
///   any other string. It does not implement `ActiveEnum`: pass the value itself
///   (`Expr::value(kind)`, not `kind.to_value()`), and list the values with `ALL`.
/// - **An `OpenAPI` schema:** utoipa's `ToSchema` derive names the values from the variants, so
///   its naming rule must agree with the declared values: `#[schema(rename_all = "snake_case")]`
///   on the type, and `#[schema(rename = "..")]` on each variant whose value is not its name's
///   snake case. `str_enum!` keeps the one literal per value; a test that the schema's `enum`
///   equals `ALL` through `as_str` catches a rename that is missing. Products gate the derive on
///   their feature: `#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(rename_all
///   = "snake_case"))]`, and `#[cfg_attr(feature = "openapi", schema(rename = ".."))]`.
///
/// ```
/// use sea_orm::entity::prelude::*;
/// use sea_orm::sea_query::ValueType;
/// use utoipa::PartialSchema;
///
/// aster_forge_macros::str_enum! {
///     /// How a remote node is reached.
///     #[derive(DeriveValueType, utoipa::ToSchema)]
///     #[sea_orm(value_type = "String", column_type = "String(StringLen::N(16))")]
///     #[schema(rename_all = "snake_case")]
///     pub enum Transport {
///         Http => "http",
///         #[schema(rename = "webdav")]
///         WebDav => "webdav",
///     }
/// }
///
/// assert_eq!(Value::from(Transport::WebDav), Value::from("webdav".to_owned()));
/// let stored = Value::from("http".to_owned());
/// assert_eq!(<Transport as ValueType>::try_from(stored).ok(), Some(Transport::Http));
/// assert!(<Transport as ValueType>::try_from(Value::from("HTTP".to_owned())).is_err());
/// let values: Vec<&str> = Transport::ALL.iter().map(|value| value.as_str()).collect();
/// assert_eq!(serde_json::to_value(Transport::schema())?["enum"], serde_json::json!(values));
/// # Ok::<(), serde_json::Error>(())
/// ```
#[macro_export]
macro_rules! str_enum {
    (
        $(#[$meta:meta])* $visibility:vis enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident => $value:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(
            ::core::fmt::Debug,
            ::core::clone::Clone,
            ::core::marker::Copy,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::hash::Hash,
        )]
        $visibility enum $name {
            $($(#[$variant_meta])* $variant,)+
        }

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

#[cfg(test)]
mod tests;
