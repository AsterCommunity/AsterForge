# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_config_macros`. See [`../../docs/src/content/docs/crates/aster_forge_config_macros.md`](../../docs/src/content/docs/crates/aster_forge_config_macros.md) for the generated contract.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, `aster_forge_config`'s `ValidateConfig` docs and `crates/aster_forge_config/tests/validation.rs`; the derive's behavior is tested from `aster_forge_config`, not here.
- Confirm the change is macro plumbing only; section validation rules belong to `aster_forge_config` and each section's owning crate.

## Ownership Boundaries

- This crate is L1 and owns one derive, `ValidateConfig` (`#[proc_macro_derive]`): it generates `impl ValidatableConfig` that validates named fields in declaration order, then runs the optional `#[validate_config(cross_section = path)]` function.
- Products never depend on it directly: `aster_forge_config` re-exports it as `aster_forge_config::ValidateConfig`.
- It owns no configuration registry, section types, loader, error types or product rules.

## Change Constraints

- Named structs only; tuple/unit structs, enums and unions produce a compile error naming the type. Generic parameters are kept and every field type gets a `ValidatableConfig` bound.
- `#[validate_config]` accepts only `cross_section = path::to::rules`; unknown keys, a non-path value and a repeated `cross_section` are compile errors.
- Resolve `aster_forge_config` through `proc-macro-crate` (`crate_name("aster_forge_config")`) and emit absolute paths by the found name so a renamed dependency works; never hard-code `aster_forge_config`.
- Emit only the `impl`; no runtime code, no lint suppression and no panic in the expansion. A hand-written `impl ValidatableConfig` next to the derive must keep failing with E0119.
- Do not add a second derive or feature here (features across crates are non-additive); a new macro needs a product call site first.
- Keep the panic-class lint denials; compile errors name no input values.

## Validation

```bash
cargo test -p aster_forge_config --test validation
cargo test -p aster_forge_config --doc
cargo clippy -p aster_forge_config_macros --all-targets --locked -- -D warnings
```

The `aster_forge_config` doctests carry the E0119/E0277 compile_fail cases (and the `db` feature pair); `tests/validation.rs` covers field order, cross-section timing, nesting and generics.
