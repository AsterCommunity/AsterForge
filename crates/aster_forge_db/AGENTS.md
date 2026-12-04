# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_db`. Treat [`../../docs/src/content/docs/crates/aster_forge_db.md`](../../docs/src/content/docs/crates/aster_forge_db.md) as authoritative for connections, retries, transactions, query helpers, and shared schemas and stores.

## Before Making Changes

1. Read `Cargo.toml`, `src/lib.rs`, the target module, `tests/sqlite.rs`, and the corresponding crate documentation.
2. For shared tables, also read the crate that owns the higher-level mechanics: runtime leases in `aster_forge_runtime`, scheduled tasks in `aster_forge_tasks`, and likewise for mail and configuration. Audit logs already live in `aster_forge_audit` (RFC 0001 phase 2), the template for moving the rest.
3. Write down `old schema/store -> Forge API -> product-owned responsibility -> required behavior tests`. Historical product migrations remain product-owned; do not pull them back into Forge.

## Ownership Boundaries

- This crate owns SeaORM connections and handles, retry classification, transactions, pagination, sorting, search, and schemas, indexes, entities, and stores for product-neutral infrastructure tables.
- `bind_limit` is the one source of each backend's bind-parameter limit (`max_bind_parameters`, `items_per_statement`). Every batch statement (multi-row `INSERT`, `IN (..)` from an unbounded list) in Forge is split by it; never hard-code a limit in a store. `tests/bind_limit.rs` (set `bind-limits`) proves the limits on all three backends.
- Until RFC 0001 phase 3 it still holds the persistence mechanics for system configuration; it moves to `aster_forge_config` the way the audit log, mail outbox, scheduled task and runtime lease tables moved to `aster_forge_audit`, `aster_forge_mail`, `aster_forge_tasks` and `aster_forge_runtime`. The database runtime component lives in `aster_forge_runtime` (feature `db`); this crate keeps only `ping_database`. Add no new table here.
- It does not own product entities, historical migrations, business repositories, permission filtering, API DTOs or text, or product statistical definitions.

## Change Constraints

- Keep features split by shared table or runtime capability. The default build must not implicitly create infrastructure tables.
- Schema constants, builders, entities, and store predicates must remain aligned. Treat field-width and index-name changes as compatibility changes. Forge-owned tables are `aster_forge_*` (indexes `idx_aster_forge_*`, every identifier within 63 bytes).
- This crate has no DDL and knows no migration names. Every table, column and index name is a constant in `schema` (`schema::<table>::*`, plus `COLUMNS`), the single source the migration entries in `aster_forge_db_migration` use. Entities keep their literal names; each table's unit test pins the entity's table and columns to `schema`.
- A schema change is an entity change here plus a new migration entry in `aster_forge_db_migration`, in the same PR. The `forge_schema` test checks that a fresh database migrated by every entry equals the entities, so an entity change without migration DDL (or the reverse) fails; it cannot tell a new entry from an edit of a shipped one. The schema snapshots of `aster_forge_db_migration` (`schema/<backend>/<table>.sql`) can: once a release stamps an entry `(released)`, a change to the schema it shipped fails, so a shipped entry never changes and a change is a new entry.
- Runtime-only consumers depend on this crate alone: no table feature may pull in `aster_forge_db_migration` or `sea-orm-migration` (`scripts/ci/check-db-runtime-isolation.py`). Store schema checks report missing tables and columns by name (`SchemaGap`), never a migration entry.
- New stores of Forge-owned tables implement `schema::ForgeStore` (RFC 0001): `DOMAIN` is the reverse-DNS name (`aster_forge_utils::reverse_dns::ReverseDns`) of the domain that owns the tables, defined once in the domain crate and shared by its store and migration set (the prefix of its migration entries), `tables()` lists `TableSpec::of::<Entity>()` for each table (columns come from the entity, never a hand-written list), and `assemble` takes a `Verified<Self>` that only `schema` can create. Stores are built only by the provided `S::connect(&ready)` (`Config = ()`) or `S::connect_with(&ready, config)`, from a `ForgeReady` that only `schema::verify` creates (through `run_product_migrations` or `SchemaPreflight`); `connect` checks in memory that the store's tables are in the verified set and never queries the database. Keep store fields private; write no per-store connect, check, "verified" flag or schema error type, and never check the schema inside a store method. Inputs a store cannot work without are its `type Config`, passed to `connect_with`, so a store never exists half-configured; optional extras may be builder methods. Components take the store, not a connection. No tuple-arity impls or macros: collecting APIs chain calls over plain data.

  ```rust
  /// Defined once; the store and the migration set both use it.
  pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.thing");

  impl ForgeStore for ThingDbStore {
      const DOMAIN: ReverseDns = DOMAIN;
      type Config = ();
      fn tables() -> Vec<TableSpec> {
          vec![TableSpec::of::<thing::Entity>()]
      }
      fn assemble(proof: Verified<Self>, (): ()) -> Self {
          Self { db: proof.into_connection() }
      }
  }
  ```
- The pre-prefix shapes live frozen in `aster_forge_db_migration::legacy`, never here.
- Claim, renew, complete, lease takeover, and mail try-claim writes need owner, token, or timestamp fences. Never create a race with a read-then-write sequence.
- Retry only errors backed by driver evidence and safe replay semantics. Do not blindly replay non-idempotent writes or work that already produced external side effects.
- Transaction diagnostics capture the real caller before entering async execution, preserve operation ancestry, and report phase/outcome/timing without raw callback errors or SQL. A dropped future has unknown durable outcome; observability must not alter transaction or retry control flow.
- Every write transaction begins through `transaction::begin` (`with_transaction`, `with_transaction_retry`, `with_effects` use it), which starts `SQLite` transactions with `BEGIN IMMEDIATE`; read snapshots stay deferred and read-only. Don't add another write-transaction entry point that skips it.
- A function that must run inside the caller's transaction (every `_in` method, the lease fence) takes `txn: &impl InTransaction`. `InTransaction` stays sealed to `DatabaseTransaction` and `TransactionRef`; `TransactionRef` never gains `TransactionTrait`, `TransactionSession`, `Deref` or an accessor for the transaction it borrows.
- Product errors from transaction callbacks return unchanged. Begin, commit, and rollback failures define the Forge DB boundary, and rollback failure must not replace the original callback error.
- Query helpers accept allowlisted columns or typed inputs, never arbitrary field strings that can be concatenated into SQL.
- Handle PostgreSQL, MySQL, and SQLite dialect differences explicitly. Passing only an in-memory SQLite test proves very little about cross-backend correctness.

## Pause Points

`pause_point!` puts named test hooks into production code. They compile to nothing unless `aster_forge_db` is built with `test-support` (or under its own `cfg(test)`). Keep that cost honest:

- **Placement.** Only place points at concurrency-critical windows that a race test needs to hold open: between a read and the write that depends on it, between a check and its use, or before and after a commit. Never use them for tracing, debugging or convenience.
- **Naming.** Name each point `<module>.<position>` (e.g. `policy_snapshot.after_read`). Names are a test contract: rename them only together with the tests that arm them.
- **Every point must be armed by at least one interleaving test** that fails without the fix it protects. Delete a point once no test arms it.
- **Features.** `test-support` and `database-container-tests` are dev-only features. Enable them only under `[dev-dependencies]`, never in a shipping build's normal dependencies. Two layers enforce this:
  - `build.rs` fails any build whose Cargo `PROFILE` is `release` (the `release` and `bench` profiles and every profile that inherits from `release`) while `test-support` is on. It deliberately ignores opt-level and debug assertions; dev-derived profiles are unguarded. `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1` (exactly `1`) is the test-only escape hatch for release-profile test runs. Set it on that test command only, never on a build that ships. Keep the error text, the `rerun-if-env-changed` directive and `tests/release_guard.rs` in sync. That test is ignored by default; run it with `cargo test -p aster_forge_db --test release_guard -- --ignored`.
  - aster-automation's test-only feature guard (AsterCommunity/aster-automation#12) checks the dependency graph in product CI, including products that ship from a dev-derived profile.

## Validation

```bash
cargo test -p aster_forge_db
cargo check -p aster_forge_db --no-default-features
cargo test -p aster_forge_db --all-features
cargo clippy -p aster_forge_db --all-targets --all-features -- -D warnings
cargo test -p aster_forge_db --test release_guard -- --ignored   # after touching build.rs
```

Schema or store changes also require PostgreSQL/MySQL migration smoke tests or consumer tests through a local patch. Concurrent-claim tests must prove one winner, no update on fence mismatch, expired takeover, and completion postconditions.
