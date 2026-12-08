# aster_forge_auth

Product-neutral local session authentication mechanics.

`aster_forge_auth` owns JWT token contracts, validation policy, token-pair issuance, and the
refresh-rotation coordinator. Product repositories own account state, database transactions,
session tables, cookies, permissions, audit events, and error presentation. Persistence is
accessed through `RefreshSessionStore`, so this crate does not depend on `SeaORM` or a product
schema.

The default `jwt` feature uses Forge HMAC for compact JWT signing and verification.
`JwtDomain` selects HS256, HS384, or HS512 at runtime. Consumers that only need password,
login backoff, or credential verification can disable default features. If you previously
selected `aws-lc-rs` or `rust-crypto` explicitly, switch the dependency to `jwt`.

```
use std::sync::Arc;
use aster_forge_auth::{AccountPublicId, AuthTokenType, JwtDomain, JwtKey, JwtLeeway, JwtSigner,
JwtVerifier, RandomIdSource, Restriction, SessionId, SessionVersion, TokenLifetime, TokenLifetimes};
use aster_forge_utils::time::{SystemClock, TimeSource};

// The process's one time source, built once at startup: the same `Arc` goes to
// `aster_forge_db::clock::Clock::new` and to every type that reads time.
let source: Arc<dyn TimeSource> = Arc::new(SystemClock);
let key = JwtKey::hmac([42; 32])?; // Product loads a dedicated random signing key.
let domain = JwtDomain::new("product", "local-web")?;
let signer = JwtSigner::new(key.clone(), domain.clone(), source.clone(), Arc::new(RandomIdSource));
let verifier = JwtVerifier::new(key, domain, JwtLeeway::secs::<0>(), source);
// The account's public id, read from the product's column; never its internal id.
let account = AccountPublicId::generate();
// Chosen for each issuance; a product reads them from its live configuration.
let lifetimes = TokenLifetimes {
access: TokenLifetime::secs::<900>(),
refresh: TokenLifetime::secs::<604_800>(),
};
let pair = signer.issue(account, SessionId::new("session-1")?,
SessionVersion::new(1), Restriction::None, lifetimes)?;
let verified = verifier.verify(&pair.access_token, AuthTokenType::Access)?;
assert_eq!(verified.claims().sub, account);
// Product persists the session before publishing pair, and checks current authorization.
```

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-beta.1`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_auth = "=0.1.0-beta.1"
# The time source in the example above comes from utils.
aster_forge_utils = "=0.1.0-beta.1"
```

## Features

Default feature: `jwt`.

Available features: `jwt`, `credentials`, `login-backoff`, `login-backoff-redis-tests`, `password`, `store`.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_auth)
- [Rust API reference](https://docs.rs/aster_forge_auth/0.1.0-beta.1)

This is a beta release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
