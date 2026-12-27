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
  Products never list Forge entries. Domain crates build their sets from `CreateForgeTable`, the
  frozen `ddl` helpers and `LegacyImport::new`, and run `testing` (feature `test-support`,
  dev-dependencies only) for the identifier and schema-equals-entity checks; `aster_forge_audit`
  is the template. All Forge tables live in their domain crates' sets (phase 3 is complete; this
  crate holds none); new tables go straight to their owning crate.
- It owns `legacy`: the frozen pre-prefix builders products' shipped migrations call, and the
  import helpers (`LegacyImport`) products use to adopt the Forge tables. TODO(1.0): delete it
  once the products have squashed their histories.
- Product repositories own their migration names and ordering, application-schema detection,
  legacy-history compatibility, data backfills, product table definitions, their import
  migrations, and their lock namespace (kept unchanged when they switch to
  `run_product_migrations`).

## Change Constraints

- One name check and one refusal report (#514): every helper that writes a table, column or
  index name from its caller into SQL text checks it with `is_plain_identifier`, and a stricter
  rule of a caller's own is written as `is_plain_identifier(name) && rule`, never as another
  check. A catalog query that compares the name as a value (`PreflightConnection::has_table`)
  does not need it. A
  refusal listed into `DbErr::Migration` goes through `RefusalReport` (cap, "and N more",
  escaped items); do not build such a list by hand.
- PostgreSQL and MySQL lock acquisition must remain connection-bound for the entire callback.
  SQLite takes its write lock up front (`BEGIN IMMEDIATE`); that lock is the migration lock.
- `ProductSteps::Until` (`forge/product_steps.rs`) is the one test-support variant in a
  production type, an exception like `aster_forge_db`'s `pause_point!` (47, #611): it lets
  `testing::run_product_migrations_until` run the production `migrate` path and stop the
  product's migrations at a named one. It exists only under `test-support`, which products enable
  in `[dev-dependencies]` alone (AsterDrive and AsterYggdrasil checked on every branch, 2026-12-10;
  AsterACME and AsterGate don't use it), and `aster_forge_db`'s build script fails a release build
  that enables it. Do not add another such variant, field or flag; a new test hook takes this
  exception's reasoning or proves the behaviour from outside.
- Callback errors return unchanged when cleanup succeeds. Cleanup failures must be composed without
  hiding the original callback failure. A failed migration `COMMIT` goes through
  `aster_forge_db::transaction::commit` and keeps its outcome classification:
  `MigrationLockError::CommitRolledBack` when the transaction provably did not commit,
  `CommitOutcomeUnknown` when it may have, with `Display` and `operator_detail` telling the operator
  to check the migration history before retrying. Never call `DatabaseTransaction::commit` directly.
- SQLite's write lock may be held by another writer in the same process, so lock-wait wording stays
  neutral ("another instance or another writer in this process").
- Forge entry names (`m<date>_<seq>_<table>`) are persistent, like lock names: never rename,
  remove or reorder an entry; only append. Forge squashes the list into a baseline at 1.0, the
  same way products squash theirs.
- The history is classified before anything runs (`inspect_forge_history`): empty, current, or
  unknown. Unknown (entries this build does not know) is refused with
  `ForgeMigrationsError::UnknownHistory` and recovery advice; keep it typed and actionable.
- Each table's entries form its domain's set, in a fixed order; sets run in domain order whatever
  the `extend` order, except that the domains a set names with `requires` run before it. An entry
  references another domain's table only through a `ForgeForeignKey` on its `CreateForgeTable`
  (always `ON DELETE RESTRICT`), and only when its set requires that domain (the snapshot check
  fails otherwise); there is no other cross-domain DDL.
  A schema change appends its entry at the end of its set. Entry names are `[a-z][a-z0-9_]*`, at
  most 126 bytes; a domain extended twice or an entry name used twice is an assembly error. The
  sequence counts from `000001` within each domain (the domain prefix keeps names apart); the sets
  still held here keep their `0001xx` numbers until they move. Columns added to an existing table
  before any release records it (mail outbox) fold into its create entry.
- Migrations are history, entities are current state. Each entry is its own module
  (`src/forge/m<date>_<seq>_<table>.rs` here, `src/migrations/` in a domain crate) carrying its
  frozen DDL; the shared helpers (`ddl`, public for domain crates) are frozen too: a new shape is
  a new helper. Names here come only from `aster_forge_db::schema`, never as literals. A schema
  change is an entity change plus a new entry, in the same PR. `testing::
  assert_schema_equals_entities` (used by `tests/forge_schema.rs` here and by each domain crate,
  on all three backends) fails when the migrated schema and the entities disagree. It compares
  two captures of the same server's own description of the table (`testing::capture_schema`:
  PostgreSQL's deparsers, MySQL's `SHOW CREATE TABLE`, SQLite's stored `CREATE` text), never a
  hand-written catalog model; the expected side is the entity's statement with the `EntityTable`
  declarations (named and unique indexes, `binary_key`, MySQL's `datetime(6)`), and an undeclared
  `aster_forge_*` table fails. It cannot tell a new entry from an edited shipped one; the release
  schema snapshots can. Products run the same check (#403): they pass the Forge sets they give
  `run_product_migrations`, whose tables are compared with a run of those sets on the scratch
  database, and declare only their own entity tables. Never make a Forge entity public for it,
  and never let a table be declared both ways; `tests/product_schema.rs` pins this.
- Each crate that owns Forge tables commits release schema snapshots, `schema/<backend>/<table>.sql`
  on all three backends, checked by `testing::assert_schema_snapshot` (pass every set of the
  crate). A snapshot lists the set's entries and the table's `SchemaCapture` after them. The
  release-PR workflow (`scripts/ci/stamp-schema-snapshots.py`) marks the entries of each published
  crate `(released)` and records the released schema; after that a change to a released entry's
  schema fails, a released entry cannot be renamed, removed or reordered, and once every entry is
  released a schema change needs a new entry (`AddForgeColumns`, `CreateForgeTable`). The
  released signal outside the snapshots is the git tag `<crate>/<version>` (for example
  `aster_forge_db/0.1.0-beta.1`), created by `forge-release.yml` after the batch publishes. Before the
  first release nothing is stamped and entries may still be edited: regenerate with
  `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`, which never rewrites a released schema. A table added
  after a release gets an empty released schema (it did not ship). Never edit or stamp a snapshot
  by hand.
- The schema check has its own regression suite, `tests/schema_cases.rs` with the cases in
  `tests/fixtures/schema_cases/` (`cases.toml` lists each with its origin). **Every schema-check
  bug lands first as a failing case** (a `wrong-<n>.sql` that captures equal, or an `equal-<n>.sql`
  that does not), and its fix turns it green; a case is never removed to make the check pass. The
  normalizers remove noise only (order, spelling, row counters); anything they would hide is a
  missed regression.
- The dependency direction is strictly migration → db: this crate's features enable the matching
  `aster_forge_db` features, never the reverse. Map store errors to entry names here if needed.
- Database backends (#293, RFC 0003 "Database backends"): `sqlite`, `postgres` and `mysql` each
  enable `aster_forge_db`'s feature and sea-orm-migration's `sqlx-*` (its table probes are
  compiled per backend). A product that depends on this crate selects them here; `build.rs`
  refuses a build in which `aster_forge_db` compiles a backend this crate lacks (it reads
  `DEP_ASTER_FORGE_DB_BACKENDS`, `aster_forge_db`'s `links` metadata), and
  `tests/backend_links.rs` (set `backend-links`) pins both directions. Driver-bound coordination
  lives in `coordination/postgres.rs` and `coordination/mysql.rs` behind one `#[cfg]` each; an
  uncompiled backend falls through to the unsupported-backend error.
- Known upstream limitation: sea-orm-migration 2.0.4 depends on sea-orm without
  `default-features = false`, so every build with this crate also gets sea-orm's `with-json`,
  `with-uuid`, `with-time`, `with-rust_decimal`, `stream`, `sqlite-use-returning-for-3_35` and
  `schema-sync` (sea-schema): 14 extra crates and +0.18 to 0.39 MB per binary, and `RETURNING`
  on SQLite (which `aster_forge_db`'s `sqlite` enables anyway). Don't work around it with a
  `[patch]`: it would apply to Forge's workspace only, so tests would differ from products.
- Every entry creates the final shape idempotently **at each step** (`IF NOT EXISTS`, indexes by
  name): MySQL has no transactional DDL, so an entry that failed halfway runs again from the start.
  It is portable across SQLite, PostgreSQL and MySQL.
- Every identifier Forge creates (tables, columns, indexes, constraints, triggers, and the names
  PostgreSQL derives) fits PostgreSQL's 63-byte limit. Choose short names deliberately; never rely
  on truncation. The table and index names an entry declares are checked at compile time: entries
  take `ForgeTableName::new(..)` (`aster_forge_` prefix, `<table>_pkey` within 63 bytes) and a
  `&'static [ForgeIndex]` (`idx_aster_forge_` prefix, 63 bytes), both `const fn`s asserting in the
  `const ENTRY`; never add a `&str` overload. What the builders produce at run time (column names,
  `<table>_<column>_seq`, `<table>_<column>_key`, inline indexes and foreign keys) stays with
  `testing::assert_forge_identifiers`, which each domain's migration test runs.
- Entries are **expand-only** and written to be safe for rolling deploys: new tables, nullable
  columns or columns with a default, and indexes. After a release, a new column on a Forge table is
  an `AddForgeColumns` entry appended to the set (never an edit of a shipped entry, never a
  hand-written `MigrationTrait`): `AddedColumn::nullable` / `AddedColumn::with_default(constant)`
  and non-unique `ForgeIndex` (a unique one fails the build) are the only shapes it can express, and the domain's tests run
  `testing::assert_expand_only` and `assert_forge_identifiers` on it. Support policy: rolling deploys are guaranteed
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
  for byte). A table's legacy shapes move with the table to its domain crate, unchanged
  (`aster_forge_audit::legacy`, `aster_forge_mail::legacy`, `aster_forge_tasks::legacy`, `aster_forge_runtime::legacy`). Imports check before they change anything, copy server-side in one transaction,
  verify counts before committing, drop the legacy table last, and are idempotent.
- The store that needs a Forge schema verifies it once per store and fails with a typed error
  naming the Forge migration; it never degrades to another schema.
- Lock namespaces are persistent coordination contracts. Products performing rolling upgrades must
  keep stable MySQL lock names and PostgreSQL advisory keys.
- `ByteExactColumns` (#468) is the one way Forge and products make an existing `MySQL` column
  byte-exact (products call it from their own migrations): always `utf8mb4_0900_bin`, never
  `utf8mb4_bin`; it keeps the column's definition from `SHOW CREATE TABLE` and refuses what it
  cannot keep before any DDL. New columns use `ddl::binary_key`.
- **Upgrade refusals go in the product preflight (#874).** Every check that refuses an upgrade
  because of the data (rows colliding under a new key, values a new rule refuses) runs in the one
  hook a product declares with `MigrationLockOptions::with_preflight`: under the lock, after both
  histories are classified and before the first Forge entry, so a refusal changes nothing on
  any backend (on MySQL a refusal from a product migration comes after committed DDL). A Forge
  helper that refuses an upgrade takes a `PreflightConnection` and returns its refusal as a
  `RefusedCheck` type in its `Ok` answer (`NameKeyColumns::check`, `aster_forge_auth`'s
  `AccountImport::check` and `TotpImport::check`), never a `SchemaManager` entry point of its
  own. Its error converts into `PreflightError` with an exhaustive `match`: a failed statement is
  `Database`, a configuration or schema that does not fit is `Unfit` (its own error, boxed),
  never a `DbErr` carrying text.
  `PreflightConnection` is read-only by contract and by type (no `execute`, no
  `ConnectionTrait`); do not add a way to write through it. The hook is not called when the run
  applies no product migration, and `testing::run_product_migrations_until` calls the same hook.
  The preflight's third argument is the `ProductContext` set with
  `MigrationLockOptions::with_product_context` (#1000): the product's runtime values Forge
  cannot know, which the run also scopes for product migrations to read with
  `ProductContext::current::<T>()` (their `up` receives no run arguments). Products pass it
  explicitly; they do not wrap `run_product_migrations` in their own `tokio::task_local!`.
- `NameKeyColumns` (feature `name-key`, #474) is a product migration helper: its `check` runs in
  the preflight; it refuses before anything changes and never renames rows; it writes keys only
  inside its one locked transaction (`fill`).
  Its container suite is the `name-key` set; its scope expressions are integers only.
- Migration-only helpers belong here rather than in `aster_forge_db`; avoid compatibility facades
  that leave two public owners for the same API.

## Validation

```bash
cargo test -p aster_forge_db_migration                                     # SQLite-only lib and legacy tests
uv run scripts/ci/crate-test-plan.py --run aster_forge_db_migration containers   # PostgreSQL and MySQL (Docker)
cargo clippy -p aster_forge_db_migration --all-targets --all-features -- -D warnings
# Each backend alone and none, the isolated builds and the `links` fixture (#293):
uv run scripts/ci/crate-test-plan.py --run aster_forge_db_migration backend-sqlite backend-postgres backend-mysql backend-none backend-links
```

Every test that starts a container sits behind the test-only `database-container-tests` and runs in
the `containers` set (RFC 0002, declared in `Cargo.toml`); a new container target joins that set.

A test that opens SQLite is gated on `sqlite`: `#[cfg(feature = "sqlite")]` on the unit test, or
`sqlite` in the target's `required-features` (`database-container-tests` includes it, since the
container suites run their cases on SQLite too). The implicit `feature-tests` set runs
`cargo test -p` for each feature configuration on its own, where no other workspace member
supplies the driver.

Coordination changes also require real PostgreSQL and MySQL concurrency coverage through
`aster_forge_test`, plus a downstream product migration test through a local patch.

