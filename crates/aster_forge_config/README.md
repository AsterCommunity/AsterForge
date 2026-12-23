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

This checkout targets `0.1.0-alpha.4`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_config = "=0.1.0-alpha.4"
```

## Features

The default `redis-rustls` selects TLS only when `redis-pubsub` is enabled.

Available features:

- `generated-secrets`: `config.toml` created from the product's template, generated secret keys written back to it, and the file kept private.
- `config-migrations`: declared migrations of renamed, reshaped and removed `config.toml` keys, applied at startup.
- `openapi`: `utoipa::ToSchema` for the public API types.
- `redis-pubsub`: Redis config reload notifications through `aster_forge_events`. Disable default features to choose a different TLS backend on `aster_forge_redis`.
- `store`: the `aster_forge_system_config` table (with its dependency-lock row table `aster_forge_system_config_lock`) through `SystemConfigStore` (built from a verified `ForgeReady`). It selects no database TLS backend; the product selects one on `aster_forge_db`.
- `migrations`: implies `store`; the domain's Forge migration set `migrations()` and the legacy-table import `legacy`.
- `database-container-tests`: test-only PostgreSQL and MySQL tests.

## System configuration writes

Register every setting that can break a cross-key rule and attach the rule to each with
`validated_with`. All writers must use the same registry. The request snapshot is an early
check: `upsert` and `upsert_in` rerun the target's validator against the transaction's rows.
Propagate any refusal from `upsert_in` so the caller rolls back even a provisional insert. There is no
reverse check when a key without a validator changes. Unregistered custom keys cannot be read
through a typed `ConfigKey` and their writes and deletes do not take the dependency lock.
`delete_custom_in` refuses both system rows and keys the registry already declares, even if
their stored source is still `custom`. A missing row still returns `KeyNotFound`.

Prefer a short, separate transaction. In a mixed transaction, take the **dependency lock
first**, then configuration rows, then other domains' locks in their prescribed order. For a
validated key, `lock_key_in`, `upsert_in` and `rewrite_value_in` acquire the singleton lock
implicitly, before the target. Even on a missing target the lock lasts until commit or
rollback. Its hold time limits throughput across all validated writers. Publish only after
commit. Two conflicting lock-row inserts return a retryable `Database` error classified as
`SerializationFailure`; retry the whole transaction.

`ensure_defaults` checks the registry defaults before opening its transaction (`InvalidRegistry`
on failure). If the registry has validators, it takes the dependency lock before retiring keys
or seeding. When stored values differ, it rechecks only newly inserted defaults with validators
against the final mix, including later declarations. It reuses locked rows without additional
queries. A conflict (`RefusedValue`) rolls back inserts, metadata repairs and deletions together.
Existing values are preserved, not audited; migrations and startup checks still handle old data.

## Redis reload hints

Each active subscription skips malformed and oversized hints (over 1 MiB). The first decode
failure logs at WARN, consecutive failures at DEBUG and the next successful decode once at INFO,
before namespace and origin filtering. This is independent of transport and reload failures.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_config)
- [Rust API reference](https://docs.rs/aster_forge_config/0.1.0-alpha.4)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
