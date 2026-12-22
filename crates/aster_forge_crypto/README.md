# aster_forge_crypto

Shared cryptographic helpers for Aster services.

The crate exposes password hashing, digest utilities, and a versioned authenticated secret
envelope shared by Aster products. It keeps the error surface narrow so services can map
cryptographic failures into their own API or domain errors without depending on
implementation-specific error types.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

```toml
[dependencies]
aster_forge_crypto = { git = "https://github.com/AsterCommunity/AsterForge", features = ["password", "sha256", "hmac", "secret-envelope"] }
```

## Features

No algorithms are enabled by default; lowercase `bytes_to_hex` and error classifications remain available.

- `password`: Argon2id hashing, bounded verification and password policy.
- `sha256`: SHA-256 digest (`sha256_hex`) and the incremental hasher `Sha256Hasher`, with length-framed fields for canonical encodings.
- `sha384`: SHA-384 digest (`Sha384Hasher`) for protocol bindings such as `at_hash`.
- `random`: operating-system CSPRNG bytes through `fill_random`.
- `signature`: opaque, algorithm-bound verification for RS256, PS256, ES256, ES384 and EdDSA (Ed25519 only) through AWS-LC; no signing, `none` or HMAC verification.
- `hmac`: HMAC-SHA-1 (for TOTP/HOTP only), -256, -384 and -512 through one typed API (`HmacAlgorithm`, `hmac_sign` returning an `HmacTag`, `hmac_verify` returning `CryptoError::MacMismatch` for a wrong tag), `HmacSha256Key` for keyed stored hashes (derived from a `MasterKey` under a label with `master-key`), and `sha256`.
- `master-key`: the validated `MasterKey`, its generation and HKDF-SHA256 subkeys (`derive_subkey`), including `sha256`; no AEAD.
- `secret-envelope-format`: `SecretEnvelope`, an envelope's format checked without a key (only `base64`).
- `secret-envelope`: existing v1 AES-256-GCM/HKDF-SHA256 envelope and the purpose-bound `SecretSealer`, including `master-key` and `secret-envelope-format`.

Select only the algorithms your application needs. Algorithms, fixed vectors and persisted formats are unchanged.

This is the only Forge crate that depends on hash, MAC, constant-time or signature-verification implementations (RFC 0001, amendment of 2026-12-08; RFC 0003 amendment for #465): other Forge crates use its API, and `scripts/ci/check-crate-layers.py` refuses a direct dependency on those primitives.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_crypto)
- [Rust API reference](https://docs.rs/aster_forge_crypto/0.1.0-beta.1)

This is a beta release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
