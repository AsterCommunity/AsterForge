# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_config`. The complete registry, value, snapshot, reload, and notification contract is in [`../../docs/src/content/docs/crates/aster_forge_config.md`](../../docs/src/content/docs/crates/aster_forge_config.md).

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, and the relevant modules. For notification changes, also read `aster_forge_events`; for persistence-boundary changes, read the `aster_forge_db::system_config` documentation and code.
- Keep four layers explicit: product definitions and normalizers, Forge registry and values, the DB store, and product-derived runtime state. Do not stir them into configuration soup.

## Ownership Boundaries

- This crate owns typed definitions and registries, structured storage-value conversion, synchronous and asynchronous runtime snapshots, diff and restart decisions, cross-process reload-notification mechanics, and (feature `generated-secrets`) the startup write-back of generated secrets to the product's static `config.toml`.
- The `aster_forge_system_config` entity, schema, and store belong to `aster_forge_db`; the table comes from the Forge migrator.
- Products own keys, categories, i18n, defaults, business normalizers and dependencies, administration APIs, permissions, audit, and derived runtime state.

## Change Constraints

- Write-path normalizers should reject bad values strictly. Runtime read helpers may fail soft and use defaults according to the existing contract. Do not conflate the two paths.
- Notifications carry product-neutral reload hints, not secrets or complete configuration snapshots.
- Value-parsing errors name the key and the shape problem but never quote the value or wrap a `serde_json` message that does; configuration values can be personal data and error text reaches logs.
- Preserve namespace and origin filtering, self-message suppression, reconnect behavior, cancellation, and observer-failure isolation.
- Configuration marked `requires_restart` must not be represented as hot-reloaded.
- `generated_secrets` never writes a secret supplied through its environment override, never puts a value in a log or an error, and refuses to replace a link, a read-only file or a non-regular file. Windows hard links are a documented, accepted gap (no stable std link count, no unsafe FFI). Every write goes through `persist` (private temp file set to exactly `0600`, fsync, rename, directory fsync); a failed directory sync after writing is an error (`DirectorySync`), while a reader's sync before using another start's file only warns. Do not add a second write path.
- The `openapi`, `sea-orm`, and `redis-pubsub` features must compile independently. The default core must not pull in a backend implicitly.

## Validation

```bash
cargo test -p aster_forge_config
cargo check -p aster_forge_config --no-default-features
cargo test -p aster_forge_config --all-features
cargo clippy -p aster_forge_config --all-targets --all-features -- -D warnings
```

Redis notification changes must run `tests/redis_config_sync.rs` and cover malformed payloads, self and namespace suppression, reconnects, cancellation, observer failures, and changed-key diffs.
