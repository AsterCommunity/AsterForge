# aster_forge_test

Shared integration-test infrastructure for Aster services.

Backing services (PostgreSQL, MySQL, Redis, Mailpit) run as shared, ownerless, health-checked
containers, created and replaced only under a host-wide lock per container. Tests take isolated
per-test databases and Redis namespaces owned by RAII guards, and immutable, fingerprint-addressed
schema templates built once under a database-server lock. Databases a crashed test leaves behind
are reclaimed by age; Redis keys it leaves behind are not, and are evicted by `allkeys-lru` under
memory pressure.

Everything here is test support code. Failures panic with descriptive messages instead of
returning recoverable errors, because a broken test environment should fail fast and loud.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.6`. Check crates.io for published availability.

```toml
[dev-dependencies]
aster_forge_test = "=0.1.0-alpha.6"
```

## Features

Default features: none.

Available features: `containers`, `logs`, `mysql`, `postgres`, `process`, `redis`, `smtp`. Select features according to the integration documentation.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_test)
- [Rust API reference](https://docs.rs/aster_forge_test/0.1.0-alpha.6)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
