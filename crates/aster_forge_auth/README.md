# aster_forge_auth

Product-neutral local session authentication mechanics.

`aster_forge_auth` owns JWT token contracts, validation policy, token-pair issuance, and the
refresh-rotation coordinator. Product repositories own account state, database transactions,
session tables, cookies, permissions, audit events, and error presentation. Persistence is
accessed through `RefreshSessionStore`, so this crate does not depend on `SeaORM` or a product
schema.

The account kernel (feature `accounts`) uses Forge HMAC for compact JWT signing and verification.
`JwtDomain` selects HS256, HS384, or HS512 at runtime. No feature is on by default: consumers
name what they use (`password`, `accounts`, `mfa`, `external`, `invitations`, `migrations`), and
consumers that only need password hashing enable `password` alone. The crate-wide items (ids, `AuthError`, the lock-order witness, the table names) are at the
root; everything else is public from its domain module (`credentials`, `tokens`, `accounts`, `sessions`, `sign_in`, `mfa`, `verification`, `flows`).

```
use std::sync::Arc;
use aster_forge_auth::sessions::SessionTokens;
use aster_forge_auth::tokens::{AuthTokenType, JwtDomain, JwtKey, JwtLeeway, JwtVerifier};
use aster_forge_utils::time::{SystemClock, TimeSource};

// The process's one time source, built once at startup: the same `Arc` goes to
// `aster_forge_db::clock::Clock::new` and to every type that reads time.
let source: Arc<dyn TimeSource> = Arc::new(SystemClock);
let key = JwtKey::hmac([42; 32])?; // Product loads a dedicated random signing key.
let domain = JwtDomain::new("product", "local-web")?;
let verifier = JwtVerifier::new(key, domain, JwtLeeway::secs::<0>(), source);
// Any stateless service verifies with the verifier alone.
// The session store signs with the verifier's key and domain (feature `accounts`): there is no
// other signer, so a token always has a session row behind it.
let tokens = SessionTokens::new(verifier.clone())?;
let verified = verifier.verify(&access_token, AuthTokenType::Access)?;
```

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.5`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_auth = { version = "=0.1.0-alpha.5", features = ["accounts"] }
# The time source in the example above comes from utils.
aster_forge_utils = "=0.1.0-alpha.5"
```

## Features

Default features: none.

Available features, by the combinations products choose (#692): `password` (hashing only),
`accounts` (the account kernel), `mfa`, `external`, `invitations`, `migrations`, and for tests
`test-support`, `database-container-tests` and `login-backoff-redis-tests`. `mfa`, `external` and
`invitations` are not additive: they change `AccountHooks` and `FlowMail`, so every crate in a
build that implements one or matches the other enables the same ones, and a product never enables
`database-container-tests`.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_auth)
- [Rust API reference](https://docs.rs/aster_forge_auth/0.1.0-alpha.5)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
