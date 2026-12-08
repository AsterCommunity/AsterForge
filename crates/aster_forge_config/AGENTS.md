# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_config`. The complete registry, value, snapshot, reload, and notification contract is in [`../../docs/src/content/docs/crates/aster_forge_config.md`](../../docs/src/content/docs/crates/aster_forge_config.md).

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, and the relevant modules. For notification changes, also read `aster_forge_events`; for persistence-boundary changes, read `src/store/`, `src/migrations/`, `tests/system_config_table.rs` and the `ForgeStore` section of the `aster_forge_db` documentation.
- Keep four layers explicit: product definitions and normalizers, Forge registry and values, the DB store, and product-derived runtime state. Do not stir them into configuration soup.

## Ownership Boundaries

- This crate owns typed definitions and registries, structured storage-value conversion, synchronous and asynchronous runtime snapshots, diff and restart decisions, cross-process reload-notification mechanics, and (features `generated-secrets` and `config-migrations`) the startup write-back of generated secrets and declared key migrations to the product's static `config.toml`.
- The `aster_forge_system_config` table belongs to this crate (RFC 0001 phase 3, #172): the crate-private entity and `SystemConfigStore` (a `ForgeStore`) behind `store`, the frozen migration entries and the legacy import behind `migrations`. Products reach the table only through `SystemConfigStore`; its record type is `SystemConfigEntry`. Writes that commit with product data take the product's transaction (`_in`); `lock_key_in` locks on every backend (a no-op `UPDATE` first on SQLite) and returns the `Locked` witness of the entry (`Locked::map`), so a product reads its clock after the lock (#404).
- Products own keys, categories, i18n, defaults, business normalizers and dependencies, administration APIs, permissions, audit, and derived runtime state.

## Change Constraints

- Write-path normalizers should reject bad values strictly. Runtime read helpers may fail soft and use defaults according to the existing contract. Do not conflate the two paths.
- `DerivedConfig` compares revisions with the `SyncRuntimeConfig` it was made with and listens to no notification (#449). `revision` moves only under the snapshot write lock, and a value is stored under the revision read together with its snapshot; keep both, or a change during a build is lost. The build function is a `fn` pointer, not a boxed closure: a derived value depends only on the configuration.
- Notifications carry product-neutral reload hints, not secrets or complete configuration snapshots.
- Value-parsing errors name the key and the shape problem but never quote the value or wrap a `serde_json` message that does; configuration values can be personal data and error text reaches logs.
- Preserve namespace and origin filtering, self-message suppression, reconnect behavior, cancellation, and observer-failure isolation.
- Every subscription compares its store with the process's cache after waits of at most `CONFIG_CHECK_INTERVAL` (#455, `src/notification/check.rs`). A key differs when `SyncRuntimeConfig::replace` would report it, so restart-only values held until restart do not. Keep the check stateless: rows remembered from an earlier read miss a change that arrived and was then undone with the undo lost, and timestamps miss deletions. A failed read retries only the check; only a failed callback schedules the full reconcile, which in a product can drop live state (AsterDrive clears its storage drivers) and must not be set off by a failing database alone.
- Configuration marked `requires_restart` must not be represented as hot-reloaded.
- `generated_secrets` never writes a secret supplied through its environment override, never puts a value in a log or an error, and refuses to replace a link, a read-only file or a non-regular file. It creates a missing file (and its directories) from the product's template, always, publishing it with a hard link (in place behind a `<file>.creating` marker where links are unavailable, refused as `Incomplete` after a crash) so a file created outside the lock is never replaced, and an existing file takes nothing from the template; the template is checked on every call (#481). An existing file that holds one of the secrets loses its group and other permissions, only through the handle its content was read from, with the mode read again through it just before the change, and only when the effective user owns it, root included; a failure is a warning in the report and never an error (#479, `generated_secrets/file_access.rs`). Windows hard links are a documented, accepted gap (no stable std link count, no unsafe FFI). Every write goes through `config_file::rewrite` and its `persist` (private temp file set to exactly `0600`, fsync, rename, directory fsync); a failed directory sync after writing is an error (`DirectorySync`), while a reader's sync before using another start's file is reported (`unsynced_directory()`) and the file is still used. `generated_secrets` and `config_migrations` are `Rewrite`s on that path; do not add a second write path.
- `config_migrations` never rewrites an environment variable (an old name refuses startup with the new one), and writes `<file>.bak-<timestamp>` before it replaces the file. Neither `config_migrations` nor `generated_secrets` (nor the write path under them) logs anything: they run before logging is set up from the configuration, so their returned reports (`Display` for the operator, keys and paths, never a value) are the only channel (#430). Do not add a log event there. The mechanism is a permanent feature; each concrete declaration (a product's, or Forge's own `LEGACY_LOGGING_OUTPUTS`) carries `TODO(1.0)` (#399).
- The `openapi`, `redis-pubsub`, `store` and `migrations` features must compile independently. The default core must not pull in a backend implicitly, and no feature selects a database TLS backend. The only Redis TLS choice is the default `redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]`, which does nothing without `redis-pubsub` (#386); config depends on `aster_forge_events` with `default-features = false`, so a product that turns config's defaults off gets no TLS through events.
- The store reads its clock only through its `aster_forge_db::clock::Clock` (#286): an inserted row (an upsert of a new key, a seed) is written with the epoch as `updated_at` and stamped after its insert (`Inserted::stamp`; a failure is `SystemConfigStoreError::AfterInsert`), a locked row's update reads it from the `Locked` witness. Never read the clock before `insert_or_lock` or `insert_locked`, or once for several rows; `tests/system_config_table/inserted_rows.rs` fails either way. `ensure_system_value_if_missing` inserts with `insert_locked` in its own transaction and stamps the same way (#273). The crate reads no clock directly: the shared clippy contract disallows `Utc::now`, `Local::now` and `SystemTime::now`, and the write path names its temporary file with a random UUID, never the time; `config_migrations` names its backup from the `TimeSource` the product passes (exemption 5 of #404: a file name, never stored or compared, read before any database exists).
- A schema change is an entity change plus a new entry in `migrations()`, in the same PR; the schema snapshots (`schema/<backend>/aster_forge_system_config.sql`) fail when a released entry changes. Container tests create the table only through `migrations()`.

## Validation

```bash
cargo test -p aster_forge_config
cargo check -p aster_forge_config --no-default-features
cargo test -p aster_forge_config --all-features
cargo clippy -p aster_forge_config --all-targets --all-features -- -D warnings
cargo test -p aster_forge_config --features migrations --test system_config_table
DOCKER_HOST=... cargo test -p aster_forge_config --features database-container-tests --test system_config_table
```

Redis notification changes must run `tests/redis_config_sync.rs` and cover malformed payloads, self and namespace suppression, reconnects, cancellation, observer failures, and changed-key diffs.
- One subscription entry point (#455): `ConfigSyncRuntime::reload_subscription(check, reconcile, reload)` with optional observers, then `run`. The check and the reconcile are required; do not add a form without them, or a product can keep stale config until restart.
