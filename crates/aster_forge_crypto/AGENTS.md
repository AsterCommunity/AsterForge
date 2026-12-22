# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_crypto`. See [`../../docs/src/content/docs/crates/aster_forge_crypto.md`](../../docs/src/content/docs/crates/aster_forge_crypto.md) for the current helpers and error boundary.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, the domain modules (`src/password.rs`, `src/digest.rs`, `src/hmac.rs`, `src/random.rs`, `src/signature.rs`, `src/envelope.rs`), the crate documentation, and fixed-vector tests.
- Before adding a primitive, confirm that at least two products share the same mechanical contract. Key lifecycle and product policy do not enter this crate merely because they are also cryptography-related.

## Ownership Boundaries

- This crate owns Argon2 password hashing and verification, SHA-256/SHA-384 digest and hex helpers, OS random bytes through `fill_random`, the fixed asymmetric signature-verification facade, the secret envelope with its validated `MasterKey` and purpose-bound `SecretSealer`, and a narrow, mappable error surface. Master-key validation rules live only in `MasterKey::new`; never add a second length check in a wrapper.
- Products own password strength, legacy-hash migration, login lockout, reset tokens, pepper, where secrets come from and when they rotate, KMS integration, and user-facing messages.

## Change Constraints

- Use mature upstream primitives. Do not invent cryptographic algorithms, encodings, or randomness schemes.
- Signature verification uses AWS-LC only here. Algorithms are one static allow-list (`RS256`, `PS256`, `ES256`, `ES384`, Ed25519 `EdDSA`), public keys bind to an algorithm at construction, and AWS-LC types or raw errors never cross the facade. Do not expose signing outside the explicit `test-support` fixture.
- `random` uses `getrandom` so OAuth2-only consumers do not compile AWS-LC; only `signature` does.
- Verification behavior must not leak additional account state. Collapse implementation errors into `CryptoError`, then let products map presentation.
- Hash output, parameter upgrades, and wire/storage compatibility are persistence contracts. Changes require a strategy for verifying and migrating old values.
- Digest helpers must define byte inputs and output size explicitly, and hex casing must remain stable.
- The envelope format has one parser, `envelope/format.rs` (`SecretEnvelope::parse`, feature `secret-envelope-format`); `decrypt_secret` and every format check use it. Do not parse `v1:<nonce>:<ciphertext>` anywhere else.
- `SecretSealer` must open every envelope `encrypt_secret` ever wrote with a key `MasterKey` accepts; envelopes of keys it refuses migrate through `decrypt_secret` with the old key bytes. Never loosen `MasterKey::new` to read them. The frozen fixtures in `tests/secret_sealer_legacy.rs` are outputs of an older release: never regenerate or edit them; add one for each new product context.

## Validation

```bash
cargo test -p aster_forge_crypto
cargo clippy -p aster_forge_crypto --all-targets -- -D warnings
```

Cover correct and incorrect passwords, malformed hashes, random salts, fixed SHA-256 vectors, empty inputs, and binary inputs.
