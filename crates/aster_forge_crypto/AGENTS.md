# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_crypto`. See [`../../docs/src/content/docs/crates/aster_forge_crypto.md`](../../docs/src/content/docs/crates/aster_forge_crypto.md) for the current helpers and error boundary.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, the domain modules (`src/password.rs`, `src/digest.rs`, `src/hmac.rs`, `src/envelope.rs`), the crate documentation, and fixed-vector tests.
- Before adding a primitive, confirm that at least two products share the same mechanical contract. Key lifecycle and product policy do not enter this crate merely because they are also cryptography-related.

## Ownership Boundaries

- This crate owns Argon2 password hashing and verification, SHA-256 digest and hex helpers, the secret envelope with its validated `MasterKey` and purpose-bound `SecretSealer`, and a narrow, mappable error surface. Master-key validation rules live only in `MasterKey::new`; never add a second length check in a wrapper.
- Products own password strength, legacy-hash migration, login lockout, reset tokens, pepper, where secrets come from and when they rotate, KMS integration, and user-facing messages.

## Change Constraints

- Use mature upstream primitives. Do not invent cryptographic algorithms, encodings, or randomness schemes.
- Verification behavior must not leak additional account state. Collapse implementation errors into `CryptoError`, then let products map presentation.
- Hash output, parameter upgrades, and wire/storage compatibility are persistence contracts. Changes require a strategy for verifying and migrating old values.
- Digest helpers must define byte inputs and output size explicitly, and hex casing must remain stable.
- The envelope format has one parser, `envelope/format.rs` (`SecretEnvelope::parse`, feature `secret-envelope-format`); `decrypt_secret` and every format check use it. Do not parse `v1:<nonce>:<ciphertext>` anywhere else.
- Envelope, ciphertext and plaintext lengths are caller contracts: `encrypt_secret`, `decrypt_secret` and `SecretEnvelope::parse` have no built-in cap, and decoding allocates before authentication. Do not add a speculative public limit without a product call site; keep the caller-contract docs when touching them (A08-1).
- `SecretEnvelope` compares ciphertext with ordinary `PartialEq` (ciphertext is not a secret); only secret-bearing types such as `MasterKey` compare in constant time. Do not derive `PartialEq` on a type holding key material or secret plaintext (A08-2).
- Retiring a previous key before every `SealedWith::Previous` secret is resealed makes those envelopes unreadable; keep the rotation obligation and its cost documented on `SecretSealer`/`SealedWith` (A08-3).
- `MIN_MASTER_KEY_DISTINCT_BYTES` is a repetition heuristic, not an entropy measure; never document acceptance as key strength (A08-6).
- `SecretSealer` must open every envelope `encrypt_secret` ever wrote with a key `MasterKey` accepts; envelopes of keys it refuses migrate through `decrypt_secret` with the old key bytes. Never loosen `MasterKey::new` to read them. The frozen fixtures in `tests/secret_sealer_legacy.rs` are outputs of an older release: never regenerate or edit them; add one for each new product context.

## Validation

```bash
cargo test -p aster_forge_crypto
cargo clippy -p aster_forge_crypto --all-targets -- -D warnings
```

Cover correct and incorrect passwords, malformed hashes, random salts, fixed SHA-256 vectors, empty inputs, and binary inputs.
