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
- It owns the runner of Forge's own migrations (RFC 0001): `ForgeMigrationSet` (one per domain,
  named by its `ReverseDns` and carrying the domain's `TableSpec`s), `ForgeMigrations` (the sets a
  product extends) and `run_product_migrations`, which runs the sets first, recorded as
  `<domain>/<entry>` in the history table `aster_forge_migrations`, then the product Migrator,
  under one lock, then verifies the history under that lock; after the commit and the lock's
  release it verifies every declared table on `db` and returns `ForgeReady`.
  Products never list Forge entries. Until phases 2–3 move the tables, this crate also holds one
  set function per current table (`TODO(RFC-0001): moves to <crate>`); new tables go straight to
  their owning crate.
- It owns `legacy`: the frozen pre-prefix builders products' shipped migrations call, and the
  import helpers (`LegacyImport`) products use to adopt the Forge tables. TODO(v1.0.0): delete it
  once the products have squashed their histories.
- Product repositories own their migration names and ordering, application-schema detection,
  legacy-history compatibility, data backfills, product table definitions, their import
  migrations, and their lock namespace (kept unchanged when they switch to
  `run_product_migrations`).

## Change Constraints

- PostgreSQL and MySQL lock acquisition must remain connection-bound for the entire callback.
  SQLite takes its write lock up front (`BEGIN IMMEDIATE`); that lock is the migration lock.
- Callback errors return unchanged when cleanup succeeds. Cleanup failures must be composed without
  hiding the original callback failure.
- Forge entry names (`m<date>_<seq>_<table>`) are persistent, like lock names: never rename,
  remove or reorder an entry; only append. Forge squashes the list into a baseline at 1.0, the
  same way products squash theirs.
- The history is classified before anything runs (`inspect_forge_history`): empty, current, or
  unknown. Unknown (entries this build does not know) is refused with
  `ForgeMigrationsError::UnknownHistory` and recovery advice; keep it typed and actionable.
- Each table's entries form its domain's set, in a fixed order; sets run in domain order whatever
  the `extend` order, so sets must not depend on each other (no cross-domain foreign keys or DDL).
  A schema change appends its entry at the end of its set. Entry names are `[a-z][a-z0-9_]*`, at
  most 126 bytes; a domain extended twice or an entry name used twice is an assembly error. Sequence ranges: `000100`–`000199` the core tables, `000200`–`000299`
  account verification and external authentication. Columns added to an existing table before
  any release records it (mail outbox, audit logs) fold into its create entry, with no range. The name constant
  lives next to the table in `aster_forge_db` (`FORGE_<TABLE>_MIGRATION`), and the table is
  described once in `aster_forge_db::forge_schema`.
- Migrations are history, entities are current state. Each entry is its own module
  (`src/forge/m<date>_<seq>_<table>.rs`) carrying its frozen DDL; the shared column helpers
  (`src/forge/ddl.rs`) are frozen too. Names come only from `aster_forge_db::schema`, never as
  literals here. A schema change is an entity change in `aster_forge_db` plus a new entry here, in
  the same PR. `tests/forge_schema.rs` (schema equals entity, facade round trip, on all three
  backends) fails when the migrated schema and the entities disagree; its allowlist of
  intentional differences carries a reason per entry. It cannot tell a new entry from an edited
  shipped one: shipped entries never change, by review, until a schema snapshot gate (#169).
- The dependency direction is strictly migration → db: this crate's features enable the matching
  `aster_forge_db` features, never the reverse. Map store errors to entry names here if needed.
- Every entry creates the final shape idempotently **at each step** (`IF NOT EXISTS`, indexes by
  name): MySQL has no transactional DDL, so an entry that failed halfway runs again from the start.
  It is portable across SQLite, PostgreSQL and MySQL.
- Every identifier Forge creates (tables, columns, indexes, constraints, triggers, and the names
  PostgreSQL derives) fits PostgreSQL's 63-byte limit; a unit test checks it. Choose short names
  deliberately; never rely on truncation.
- Entries are **expand-only** and written to be safe for rolling deploys: new tables, nullable
  columns or columns with a default, and indexes. Support policy: rolling deploys are guaranteed
  only from Forge 1.0 on, and for a product only from its first stable release; before that a Forge
  or product release may require upgrading all instances together, and must say so in its release
  notes (the `aster_forge_` adoption release is one). Drops, renames, type narrowing and `NOT NULL` without a default
  follow expand/contract over two releases.
- Every release that appends an entry lists it under a **Migrations** heading in `CHANGELOG.md`.
- Product rules, documented for products in `forge.rs` and the crate docs: products start through
  `run_product_migrations` (in tests too), never `MigratorTrait::up`; Forge runs first in its own
  history, and product migrations may depend on Forge tables only through Forge facades and the
  import helpers.
- `legacy` is frozen: never change a builder, name or constant there (a test pins the SQL byte
  for byte). Imports check before they change anything, copy server-side in one transaction,
  verify counts before committing, drop the legacy table last, and are idempotent.
- The store that needs a Forge schema verifies it once per store and fails with a typed error
  naming the Forge migration; it never degrades to another schema.
- Lock namespaces are persistent coordination contracts. Products performing rolling upgrades must
  keep stable MySQL lock names and PostgreSQL advisory keys.
- Migration-only helpers belong here rather than in `aster_forge_db`; avoid compatibility facades
  that leave two public owners for the same API.

## Validation

```bash
cargo test -p aster_forge_db_migration
cargo test -p aster_forge_db_migration --all-features --test forge_tables --test forge_migrations   # MySQL in CI
cargo clippy -p aster_forge_db_migration --all-targets --all-features -- -D warnings
```

Coordination changes also require real PostgreSQL and MySQL concurrency coverage through
`aster_forge_test`, plus a downstream product migration test through a local patch.

