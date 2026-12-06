# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_audit`. Treat [`../../docs/src/content/docs/crates/aster_forge_audit.md`](../../docs/src/content/docs/crates/aster_forge_audit.md) as the source of truth for lifecycle, buffered-writer, table and product-boundary behavior.

## Before Making Changes

- Read the crate documentation, `Cargo.toml`, `src/lib.rs`, `src/db_writer.rs`, `src/store/`, `src/migrations/`, and the relevant `aster_forge_runtime`, `aster_forge_db` (`schema`: `ForgeStore`, `ForgeReady`) and `aster_forge_db_migration` (`ForgeMigrationSet`, `CreateForgeTable`, `test_support`) documentation.
- Map the shutdown dependencies first: what stops producing audit records, when lifecycle events are recorded, when buffers flush, and when database handles close.

## Which Entry Point (#272)

- Two write semantics, one entry point each. **Best-effort** (the default): `AuditWriter`, outside the business transaction, never rolls the business back; failed writes are retained and replayed (`create_many` over `unconfirmed()`). **Atomic** (the exception): `create_in` / `create_many_in` with the product's `&impl InTransaction`; any audit failure, an `IdempotencyConflict` included, rolls the business back by design.
- Never add a third mode that writes on the caller's connection and swallows the error, and don't restore the withdrawn savepoint promise of `create_many_in`. The crate docs open with this table; keep the docs, the crate rustdoc and this file in step.

## Ownership Boundaries

- This crate owns the generic audit runtime component, startup and shutdown phases, buffered DB writer, and flush mechanics.
- It owns the `aster_forge_audit_logs` table (RFC 0001 phase 2, the template every other domain copies):
  - `src/store/` (feature `store`): `pub const DOMAIN`, `AuditLogStore` (`impl ForgeStore`), the facade types, and the entity, which is crate-private (`compile_fail` doctests prove `Entity`, `Model`, `ActiveModel` and `Column` do not resolve outside).
  - `src/migrations/` (feature `migrations`, depends on `store`): `pub fn migrations()`, one frozen module per entry, the schema names the entries use (`names.rs`), and `legacy` (the frozen pre-prefix builders and `import()`).
- Products own `AuditAction`, entity types, detail schemas, redaction, permissions, presentation, statistical definitions, and the decision to record a given action.
- Products pass the components the shutdown record waits for (for example `aster_forge_mail::MAIL_OUTBOX_COMPONENT`) to every constructor. This crate does not depend on `aster_forge_mail` and has no default dependencies.

## Change Constraints

- Component names, dependencies, and phases are cross-crate contracts. When changing them, inspect the runtime, mail, DB, and consumer graphs together.
- Clearly distinguish best-effort lifecycle audit from mandatory flush failure policy. Do not collapse them into one error class.
- Queue overflow, delayed flush, direct-write fallback, and shutdown flush must not lose records or create uncontrolled duplication.
- Writers must be explicitly owned, started, drained, and joined. Global manager APIs have been removed; do not restore global state or implicit pre-start fallback.
- Features stay exactly `store` and `migrations`. Neither selects a database TLS backend: `aster_forge_db`, `aster_forge_db_migration` and `sea-orm` are depended on with `default-features = false` and no TLS feature; only dev-dependencies pick `rustls`. `store` must not pull in `aster_forge_db_migration` or `sea-orm-migration` (`scripts/ci/check-db-runtime-isolation.py`).
- Store errors are `AuditLogStoreError`: a refused value is `InvalidEntry { field, problem }`, never `DbError::non_retryable(text)`, a key taken by a different request is `IdempotencyConflict` (one variant for single and batch creates, naming no key or value), and `Database(DbError)` is the typed `#[source]` with a fixed `Display`. The driver error stays inside `DbError` (its `DriverError`, #305): `Display` and `Debug` show only the kind and codes, and only the never-log `driver()` accessor returns the raw error (root AGENTS.md "Error types", R2 and R4). A new rule is a new `AuditLogFieldProblem` variant.
- Reads that must agree with each other (the cursor page and its total) run in one `with_read_snapshot`.
- Creates are idempotent (#232). `AuditLogCreate` requires an `IdempotencyKey` (unique, byte-wise `ddl::binary_key` column) and the row stores `request_digest`, SHA-256 over the versioned tag and every content field, never `created_at` or another time (`src/store/digest.rs`; the encoding is a persistent contract pinned by a test: changing it needs a new tag and a migration of stored digests). A single create is one `INSERT ... ON CONFLICT (idempotency_key) DO NOTHING` (`on_conflict_do_nothing_on`, `ON DUPLICATE KEY UPDATE id = id` on `MySQL`; never `INSERT IGNORE`) and never reads its own row back: `Created` is built from the validated, normalized request and the id the insert reported, so no failure after the write can report a stored row as failed (#211). Only a conflict reads, with a locking read, and compares digests: equal is `AlreadyPresent`, different is `IdempotencyConflict`. A batch folds repeated keys before any write (same content one entry, different content a conflict), then splits the entries by `aster_forge_db::bind_limit` (never a local limit) into chunks of one multi-row insert with the same clause and one locking read of every key's digest. `create_many` commits each chunk on its own and reports the requests left unconfirmed (`AuditLogBatchError`), so a replay keeps the chunks written before a failure; the writer runs every chunk in one transaction and rolls back on any mismatch; `create_many_in` runs the chunks directly in the product's `&impl InTransaction`, with no savepoint (a lent `TransactionRef` can't begin one), so after any error but an invalid request or a key repeated inside the batch the product rolls its transaction back. Debug output of `AuditLogBatchError` shows only the error's variant and classification, never values, keys or driver text. Replay deduplicates only while the original row exists: an entry retention purged is created again. Its outcome does not split created from already present: `MySQL`'s driver counts a skipped duplicate as affected. Concurrent overlapping batches may deadlock on `MySQL`; that is a retryable error and a retry is safe. The insert's own lost response stays an unknown outcome that a retry with the same key and request resolves; never document an error as "not written" without that exception. Never use `ActiveModel::insert`, which reads back on `MySQL`. Values the backends would store differently are normalized before every write, today `created_at` to microseconds. Keep the create entry points to `create_in`, `create_many_in` (atomic) and `create_many` (replay behind `AuditWriter`); `AuditLogStore::create` was removed under #272 and must not come back, nor any other sibling.
- The pause points `audit_log_cursor.after_count`, `audit_log_create.after_insert` are test contracts armed by `tests/audit_table.rs`; rename them only together with that test. The `_in` methods take `&impl InTransaction` and are the atomic entry point only (#272).
- Products reach the table only through `AuditLogStore`; keep the entity and row types crate-private. A missing capability is a new store method, with an `_in(&DatabaseTransaction, ..)` variant when the write must commit with product data.
- Migrations are history, the entity is current state. A schema change is an entity change plus a new entry module appended to `migrations()`, in the same change; a released entry and the `ddl` helpers never change. Entry names are `m<date>_<seq>_<table>`, the sequence counting from `000001` within the domain; they are recorded as `com.astercosm.forge.audit/<entry>` and are persistent once released.
- `legacy` is frozen byte for byte (`tests/legacy_schema.rs` pins the SQL). Its `import()` derives the key `legacy:<id>` (`DerivedValue::PrefixedText`, part of the unique-key checks) and the digest (`DerivedValue::ComputedBytes`, the store's own function) through `LegacyImport::derived_columns`; the legacy table is never altered. TODO(v1.0.0): delete it once the products have squashed their histories.

## Validation

```bash
cargo test -p aster_forge_audit
python3 scripts/ci/crate-test-plan.py --run aster_forge_audit migrations   # SQLite: store, writer, schema, legacy, doctests
python3 scripts/ci/crate-test-plan.py --run aster_forge_audit containers   # PostgreSQL and MySQL (Docker)
cargo clippy -p aster_forge_audit --all-targets --all-features -- -D warnings
python3 scripts/ci/check-db-runtime-isolation.py
```

Cover idempotent creates on every backend (the same request twice, a rebuilt `created_at`, a different content per field, case-distinct keys, a retry after a create cancelled after its insert, concurrent creates, retried, overlapping and conflicting batches, a conflicting batch in a lent `TransactionRef`, a batch above every backend's bind-parameter limit and a failed chunk keeping the chunks before it, the legacy key derivation and collision), pre-start admission rejection, batching, delay, overflow, retained failures, unknown commits, cancellation, drain deadlines, component dependency order, runtime error propagation, and the startup contract on every backend: the audit set yields a store, a missing table or column is reported exactly, a domain extended twice and an unknown history are refused. Container tests create the table only through this crate's migrations and `run_product_migrations`.
