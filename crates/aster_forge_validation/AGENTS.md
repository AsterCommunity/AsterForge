# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_validation`. See [`../../docs/src/content/docs/crates/aster_forge_validation.md`](../../docs/src/content/docs/crates/aster_forge_validation.md) for display, email-policy, and filename contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, the target module, the crate documentation, and existing boundary tests.
- Decide whether the rule is cross-product input validation or product policy. For example, email syntax can be shared, while deciding which domains may register remains product-owned.

## Ownership Boundaries

- This crate owns display-text and public-asset URL handling, email normalization, email allow/block entry parsing, filename normalization, generic copy-name mechanics, and the case- and form-insensitive name key (`name_key`, feature `name-key`, #474).
- Products own username and password policy, branding defaults, allowlist switches and precedence, uniqueness, permissions, error codes, and localization.
- Internal object-key safety belongs to `aster_forge_storage_core`; do not use filename validation as a substitute.

## Change Constraints

- Every length limit must state whether it counts bytes or characters. Truncation must preserve UTF-8 boundaries. Username lengths are bytes; policies are ASCII-only, so bytes equal characters.
- Keep strict write normalizers separate from fail-soft runtime readers. Falling back for bad historical values must not weaken validation for new writes.
- Preserve exact email and domain matching semantics. Do not add suffix or wildcard matching implicitly. The email domain's UTS 46 mapping comes from the `idna` crate; upgrading `idna` or its Unicode data is a persistence-contract change (stored addresses are account keys) and needs migration assessment, never a silent dependency upgrade.
- A `Username` holds one value: trimmed, policy-checked and ASCII-lowercased. Do not add a separate display form or non-ASCII folding; policies stay ASCII-only and never allow `@` (it marks an email `LoginIdentifier`).
- Filename normalization, reserved names, invalid characters, and copy suffixes must remain stable across platforms. Copy numbers are base-10 `u32` values, so leading zeros are canonicalized (`file (007)` continues at `file (8)`).
- Filenames, `DisplayText` and `PublicAssetUrl` reject Unicode category Cf format characters (zero-width and bidi controls) with `ForbiddenChar`, aligned with the email parser; `ControlChar` stays for category Cc. The shared const table in `text.rs` is checked against `unicode-properties` for every scalar value.
- One Unicode normalizer (#513): every NFC, NFD and NFKC step (file names, email addresses, the name key's folding) goes through the private `unicode` module, which uses the pinned `icu_normalizer`. Do not add a second normalization crate or call `icu_normalizer` from another module of `src/`; the pinned vectors in `src/filename/tests.rs` and `tests/name_key.rs` hold the paths together.
- Name keys are stored: the folding (NFD, full case folding, `ı` to `i`, NFC), the hash tag and the exact `icu_normalizer` / `icu_casemap` versions are a persistence contract. Never edit a pinned vector in `tests/name_key.rs` or loosen a version pin to make a test pass; a different folding is a new tag (`/v2`) and a product migration that recomputes every key. Only `FoldedName::key` computes a `NameKey`; add no public constructor from bytes (the sea-orm and serde readers accept exactly 16 bytes). `Debug` of `FoldedName` and `NameKey` stays opaque: a key reveals a guessable name. The data crates (`icu_*_data`) are pinned exactly too.
- `ValidationError` remains product-mappable and must not hard-code HTTP status, field paths, or localized envelopes.
- `ValidationError` `Display`, `Debug` and `message()` must never embed the validated input; build messages from the field label and fixed limits, give every new failure a `ValidationErrorKind`, and attach raw input only through `with_input()` for UI paths.

## Validation

```bash
cargo test -p aster_forge_validation
cargo clippy -p aster_forge_validation --all-targets -- -D warnings
```

Cover Unicode normalization, multibyte boundaries, control characters, whitespace, Windows reserved names, copy-name limits, email case and domain extraction, exact-domain matching, and public asset URL schemes, paths, and whitespace.
