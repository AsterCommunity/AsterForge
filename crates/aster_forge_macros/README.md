# aster_forge_macros

Product-neutral declarative macros for string-valued enums, with one declaration syntax:

- `wire_enum!`, for an **open** set (a protocol value): known-value mappings, an `Unknown(String)` variant, Serde support, owned `String` conversions, and a borrowed `as_str(&self) -> &str` with `Display` (a known value or the retained unknown string).
- `str_enum!`, for a **closed** set (a setting, a stored column, a CLI argument): `as_str`, `Display`, `FromStr` that refuses any other string with a `StrEnumError` (it lists the allowed values, never the input), `ALL`, a derived `Serialize` with each variant renamed to its value, and a `Deserialize` from a string through `FromStr`.

It does not define product status names, protocol decisions, validation methods, or runtime behavior. It is a declarative macro crate, not a procedural macro, and has no production dependencies. A `str_enum!` type that is a sea-orm column or an `OpenAPI` schema uses those crates' own derives inside the macro: sea-orm's `DeriveValueType` with `value_type = "String"`, and utoipa's `ToSchema` derive, which reads the generated serde renames (see the macro docs). Consumers must depend directly on `serde` with its `derive` feature.

```rust
use aster_forge_macros::wire_enum;

wire_enum! {
    /// Product-owned status.
    pub enum Status {
        /// Ready to proceed.
        Ready => "ready",
    }
}

assert_eq!(Status::from("future".to_owned()), Status::Unknown("future".into()));
```

Mappings are case-sensitive; empty strings, Unicode, and other unknown values are preserved verbatim. Non-string inputs are rejected during deserialization. `Unknown` is a reserved variant name, at least one known variant is required, and duplicate wire values fail at compile time. Known-variant metadata is used for documentation. Per-variant `cfg` attributes and custom Serde representations are not supported; apply `cfg` to the entire macro invocation when conditionally enabling it. `as_str` borrows the value (it takes the enum's visibility) and `Display` writes it, so showing or comparing a value needs no clone. Consumers remain responsible for bounding response bodies, deciding whether an unknown value is executable, and mapping product errors. The generated Serde paths require the consumer dependency to be named `serde`.

```sh
cargo test -p aster_forge_macros --locked
cargo clippy -p aster_forge_macros --all-targets --locked -- -D warnings
```

Tests cover known and unknown string round-trips, case sensitivity, empty values, Unicode, long values, control characters, rejection of non-string inputs, path hygiene (`as_str` and `Display` under a caller trait with its own `as_str(&self)` and without the prelude), and compile-fail contracts. See [`docs/src/content/docs/crates/aster_forge_macros.md`](../../docs/src/content/docs/crates/aster_forge_macros.md) for the full integration guide.

License: MIT OR Apache-2.0.
