# aster_forge_config

Shared runtime configuration primitives for Aster services.

This crate owns product-neutral configuration mechanics: typed configuration
definitions, registry construction, storage value conversion, in-process
runtime snapshots, reload diffing, and cross-process reload notifications.
Product crates still own their concrete database entities, repositories,
localized labels, config keys, domain-specific normalizers, and any derived
runtime state that is built from configuration values.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-beta.1`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_config = "=0.1.0-beta.1"
```

## Features

Default features: none.

Available features:

- `generated-secrets`: `config.toml` created from the product's template, generated secret keys written back to it, and the file kept private.
- `config-migrations`: declared migrations of renamed, reshaped and removed `config.toml` keys, applied at startup.
- `openapi`: `utoipa::ToSchema` for the public API types.
- `redis-pubsub`: Redis config reload notifications through `aster_forge_events`. It selects no Redis TLS backend; the product selects one on `aster_forge_redis`.
- `store`: the `aster_forge_system_config` table (with its dependency-lock row table `aster_forge_system_config_lock`) through `SystemConfigStore` (built from a verified `ForgeReady`). It selects no database TLS backend; the product selects one on `aster_forge_db`.
- `migrations`: implies `store`; the domain's Forge migration set `migrations()` and the legacy-table import `legacy`.
- `database-container-tests`: test-only PostgreSQL and MySQL tests.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_config)
- [Rust API reference](https://docs.rs/aster_forge_config/0.1.0-beta.1)

This is a beta release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
