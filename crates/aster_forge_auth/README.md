# aster_forge_auth

Product-neutral local session authentication mechanics.

`aster_forge_auth` owns JWT token contracts, validation policy, token-pair issuance, and the
refresh-rotation coordinator. Product repositories own account state, database transactions,
session tables, cookies, permissions, audit events, and error presentation. Persistence is
accessed through `RefreshSessionStore`, so this crate does not depend on `SeaORM` or a product
schema.

JWT support is the `jwt` feature and needs exactly one backend feature: `aws-lc-rs` (default)
or `rust-crypto`, each of which enables `jwt`. Consumers that need only `password`,
`login-backoff` or `credentials` disable default features and compile no JWT code and no `jsonwebtoken`.
Nothing is installed at startup: jsonwebtoken picks its process-wide crypto provider from the
one backend compiled in. A second jsonwebtoken backend enabled anywhere in the dependency graph
fails the build (find it with `cargo tree -e features -i jsonwebtoken`). Signing algorithms
remain a runtime `JwtPolicy` choice.

```
use aster_forge_auth::{AuthTokenType, JwtKey, JwtPolicy, JwtSigner, JwtVerifier,
AccountPublicId, Restriction, SessionId, SessionVersion};

let key = JwtKey::hmac([42; 32])?; // Product loads a dedicated random signing key.
let policy = JwtPolicy::new("product", "local-web", 900, 604_800)?;
let signer = JwtSigner::with_system_clock(key.clone(), policy.clone());
let verifier = JwtVerifier::with_system_clock(key, policy);
// The account's public id, read from the product's column; never its internal id.
let account = AccountPublicId::generate();
let pair = signer.issue(account, SessionId::new("session-1")?,
SessionVersion::new(1), Restriction::None)?;
let verified = verifier.verify(&pair.access_token, AuthTokenType::Access)?;
assert_eq!(verified.claims().sub, account);
// Product persists the session before publishing pair, and checks current authorization.
```

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.3`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_auth = "=0.1.0-alpha.3"
```

## Features

Default features: `aws-lc-rs`.

Available features: `aws-lc-rs`, `credentials`, `jwt`, `login-backoff`, `login-backoff-redis-tests`, `password`, `rust-crypto`. Select features according to the integration documentation.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_auth)
- [Rust API reference](https://docs.rs/aster_forge_auth/0.1.0-alpha.3)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
