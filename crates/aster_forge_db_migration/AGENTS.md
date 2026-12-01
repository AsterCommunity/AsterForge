# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to
`aster_forge_db_migration`. Treat
[`../../docs/crates/aster_forge_db_migration.md`](../../docs/crates/aster_forge_db_migration.md)
as authoritative for migration coordination and schema helpers.

## Before Making Changes

1. Read `Cargo.toml`, `src/lib.rs`, the target module, tests, and the crate documentation.
2. Inspect at least one product migration crate using the API. Products retain their migration
   lists, history policy, business tables, and compatibility decisions.
3. Keep helpers portable across PostgreSQL, MySQL, and SQLite unless the API name explicitly
   declares a backend restriction.

## Ownership Boundaries

- This crate owns product-neutral migration execution mechanics: cross-process serialization,
  backend-specific migration locks, migration-only index helpers, and portable column builders.
- It owns the migrations of Forge's own infrastructure tables (runtime leases today) and delivers
  them as one ordered list, `forge_migrations()`. Products register that list once in their
  Migrator; every later Forge schema change is a new entry in it.
- It may provide adapters for `sea_orm_migration::MigratorTrait`, but it does not own a product's
  migration list or historical migration policy.
- Product repositories own where `forge_migrations()` sits in their Migrator, their own migration
  names and ordering, application-schema detection, legacy-history compatibility, data backfills,
  and product table definitions.

## Change Constraints

- PostgreSQL and MySQL lock acquisition must remain connection-bound for the entire callback.
- Callback errors return unchanged when cleanup succeeds. Cleanup failures must be composed without
  hiding the original callback failure.
- Forge migration names (`forge_m<date>_<seq>_<what>`) are persistent contracts recorded in product
  migration histories, like lock names: never rename, remove or reorder an entry; only append.
- Every Forge migration is idempotent and inspects the catalog first, so it is safe on a fresh
  database, on tables a product created under its own migration names, and when run twice. It is
  portable across SQLite, PostgreSQL and MySQL. Write `down` with the same care, or make it a
  documented no-op when the object may belong to a product migration.
- The store that needs a Forge schema change verifies it once per store and fails with a typed
  error naming the missing Forge migration; it never degrades to the old schema.
- Lock namespaces are persistent coordination contracts. Products performing rolling upgrades must
  keep stable MySQL lock names and PostgreSQL advisory keys.
- Migration-only helpers belong here rather than in `aster_forge_db`; avoid compatibility facades
  that leave two public owners for the same API.

## Validation

```bash
cargo test -p aster_forge_db_migration
cargo clippy -p aster_forge_db_migration --all-targets -- -D warnings
```

Coordination changes also require real PostgreSQL and MySQL concurrency coverage through
`aster_forge_test`, plus a downstream product migration test through a local patch.

