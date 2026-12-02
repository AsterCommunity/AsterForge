# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to
`aster_forge_db_migration`. Treat
[`../../docs/src/content/docs/crates/aster_forge_db_migration.md`](../../docs/src/content/docs/crates/aster_forge_db_migration.md)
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
- It owns the migrations of Forge's own infrastructure tables (runtime leases, scheduled tasks,
  mail outbox, audit logs, system config) and delivers them as one ordered list,
  `forge_migrations()`. Products register that list once in their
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
  `sea-orm-migration` 2.0 treats the history as a set (pending = listed but not recorded, run in
  list order; recorded but not listed = hard startup error; only PostgreSQL wraps each migration in
  a transaction), so a removed or renamed entry breaks every deployed product.
- `forge_migrations()` is a list of per-table groups (`MigrationGroup`), in a fixed order:
  `runtime_leases` always, then one group per table feature (`scheduled-task`, `mail-outbox` /
  `mail-outbox-native-tls`, `audit-log`, `system-config`). A new Forge-owned table adds a feature
  and appends its group at the end of the list; a schema change to a table appends its entry at
  the end of that table's group, never in another group. Groups must not depend on each other.
- Name ranges for concurrent work are reserved per change set (for example
  `forge_m20261202_000100`–`000199` for one change, `000200`–`000299` for the next); whoever merges
  second rebases, nobody renumbers another change's range. The name constant lives next to the
  table it migrates in `aster_forge_db` (`FORGE_<TABLE>_MIGRATION`).
- Every Forge migration is idempotent **at each step** and inspects the catalog first: MySQL and
  SQLite have no transactional DDL, so an entry that failed halfway runs again from the start. It
  is safe on a fresh database, on tables a product created under its own migration names
  (including only some of the indexes), and when run twice. It is portable across SQLite,
  PostgreSQL and MySQL. Write `down` with the same care, or make it a documented no-op when the
  object may belong to a product migration.
- Entries are **expand-only** and written to be safe for rolling deploys: the new instance migrates
  while old instances keep serving on the new schema. Support policy: rolling deploys are
  guaranteed only from Forge 1.0 on, and for a product only from its first stable release. Before
  that, a Forge or product release may require upgrading all instances together, and must say so
  in its release notes. An entry may only add new tables, nullable columns or
  columns with a default, and indexes. Drops, renames, type narrowing and `NOT NULL` without a
  default follow expand/contract: release N adds the new shape and the code writes both shapes;
  products adopt it; a later release removes the old shape in a new entry.
- A table entry creates the table from its builder when missing, then adds whatever is missing.
  Once a table is in `forge_migrations()`, its `create_*_table` builder shape is frozen; new
  columns ship only as new entries.
- Every release that appends an entry lists it under a **Migrations** heading in `CHANGELOG.md`:
  rolling a binary back across an applied entry fails startup ("Migration file ... is missing").
- Product rules, documented for products in `forge.rs` and the crate docs: `extend(forge_migrations())`
  is the last line of the product list forever; product migrations never depend on a Forge-owned
  table (no FK, DDL or backfill); downgrading Forge across an entry is unsupported; products start
  through `run_product_migrations` (lock, `up`, `verify_forge_migrations_applied`) instead of
  calling `MigratorTrait::up` directly, in tests too.
- `verify_forge_migrations_applied` requires the Forge entry itself to have run; a table a product
  created under its own migration name does not stand in for it.
- The store that needs a Forge schema change verifies it once per store and fails with a typed
  error naming the missing Forge migration; it never degrades to the old schema.
- Lock namespaces are persistent coordination contracts. Products performing rolling upgrades must
  keep stable MySQL lock names and PostgreSQL advisory keys.
- Migration-only helpers belong here rather than in `aster_forge_db`; avoid compatibility facades
  that leave two public owners for the same API.

## Validation

```bash
cargo test -p aster_forge_db_migration
cargo test -p aster_forge_db_migration --all-features --test forge_tables
cargo clippy -p aster_forge_db_migration --all-targets --all-features -- -D warnings
```

Coordination changes also require real PostgreSQL and MySQL concurrency coverage through
`aster_forge_test`, plus a downstream product migration test through a local patch.

