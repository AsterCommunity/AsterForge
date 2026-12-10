# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_db`. Treat [`../../docs/src/content/docs/crates/aster_forge_db.md`](../../docs/src/content/docs/crates/aster_forge_db.md) as authoritative for connections, retries, transactions, query helpers and the `ForgeStore` mechanism.

## Before Making Changes

1. Read `Cargo.toml`, `src/lib.rs`, the target module, `tests/sqlite.rs`, and the corresponding crate documentation.
2. Forge-owned tables live in their domain crates (`aster_forge_audit`, the template, `aster_forge_mail`, `aster_forge_tasks`, `aster_forge_runtime`, `aster_forge_config`); read the owning crate for a table change.
3. Write down `old schema/store -> Forge API -> product-owned responsibility -> required behavior tests`. Historical product migrations remain product-owned; do not pull them back into Forge.

## Ownership Boundaries

- This crate owns SeaORM connections and handles, retry classification, transactions, pagination, sorting, search, and the `ForgeStore` / `ForgeReady` mechanism every domain store uses. It owns no table (RFC 0001): every Forge table lives in its domain crate. The database runtime component lives in `aster_forge_runtime` (feature `db`), which pings with sea-orm's `DatabaseConnection::ping`. Add no table here.
- `bind_limit` is the one source of each backend's bind-parameter limit (`max_bind_parameters`, `items_per_statement`). Every batch statement (multi-row `INSERT`, `IN (..)` from an unbounded list) in Forge is split by it; never hard-code a limit in a store. `tests/bind_limit.rs` (set `bind-limits`) proves the limits on all three backends.
- It does not own product entities, historical migrations, business repositories, permission filtering, API DTOs or text, or product statistical definitions.

## Change Constraints

- Features are runtime capabilities (the database backends `sqlite`, `postgres`, `mysql`, the TLS backends, test support), never tables: this crate creates and owns no infrastructure table.
- Driver types (`sea_orm::sqlx`, `RuntimeErr::SqlxError`, `SqlxSqliteConnector`, the `get_*_connection_pool` accessors, `DatabaseConnectionType::Sqlx*`) exist only for the compiled backends (#293). Keep them in `database_error_kind` (`lib.rs`), `connection.rs`, `connection/sqlite.rs`, `connection/writable.rs` (the write probe of network pools, #467: it relies on sqlx sending an argument-free `&str` as a simple query, never prepared, and connecting by host name on every new connection; recheck both on every sqlx upgrade) and the pool-size check of `testing/lock_wait.rs`, behind `#[cfg(feature = "...")]`, and give every zero-backend gap an `#[expect(..., reason)]` or a `#[cfg(not(...))]` branch; per-backend SQL matches on `DatabaseBackend` and needs no cfg. A URL for a backend the build lacks fails `require_supported_scheme` with `DbConfigProblem::BackendNotCompiled` before any connection. `build.rs` publishes the compiled backends as `links` metadata for `aster_forge_db_migration`; keep the `backends=` format in sync with its build script. Tests that open SQLite are gated on `sqlite` (module `#[cfg(all(test, feature = "sqlite"))]`, or `required-features` for integration targets); the `backend-*` sets run each backend alone and none.
- A failed `COMMIT` on an integrity constraint is a known rollback on `PostgreSQL` and `SQLite` and stays unknown on `MySQL` (`commit_outcome_known_rolled_back`, #575). The `SQLite` half relies on sea-orm dropping the failed transaction while it still holds the connection and on sqlx-sqlite queueing that `ROLLBACK` ahead of the next borrower's statements: recheck both on every sea-orm or sqlx upgrade; `transaction::tests::commit_outcome::with_transaction_reports_a_deferred_key_failure_as_a_rollback` (the next `BEGIN IMMEDIATE` on the one writer connection) pins it. `testing::commit_failure::fail_commit` is `PostgreSQL` only and must stay a real unknown outcome (the session ends during `COMMIT`), never a constraint that fails at `COMMIT`.
- This crate has no DDL and knows no migration names or table names. A domain crate's table, column and index names live in its `migrations` module; a schema change there is an entity change plus a new entry in that crate's set, checked by its schema-equals-entity test and its release schema snapshots (`schema/<backend>/<table>.sql`).
- Runtime-only consumers depend on this crate and a domain crate's `store`: neither may pull in `aster_forge_db_migration` or `sea-orm-migration` (`scripts/ci/check-db-runtime-isolation.py`). Schema checks report missing tables and columns by name (`SchemaGap`), never a migration entry.
- Stores of Forge-owned tables implement `schema::ForgeStore` (RFC 0001): `DOMAIN` is the reverse-DNS name (`aster_forge_utils::reverse_dns::ReverseDns`) of the domain that owns the tables, defined once in the domain crate and shared by its store and migration set (the prefix of its migration entries), `tables()` lists `TableSpec::of::<Entity>()` for each table (columns come from the entity, never a hand-written list), and `assemble` takes a `Verified<Self>` that only `schema` can create. Stores are built only by the provided `S::connect(&ready, ())` (`Config = ()`) or `S::connect(&ready, config)`, from a `ForgeReady` that only `schema::verify` creates (through `run_product_migrations` or `SchemaPreflight`); `connect` checks in memory that the store's tables are in the verified set and never queries the database. Keep store fields private; write no per-store connect, check, "verified" flag or schema error type, and never check the schema inside a store method. A startup decision that depends on tables outside the verified set (another component's) asks `ForgeReady::missing_tables` (#530), never a stand-in store or entity (migration-time existence checks, before any proof exists, are outside this rule). Inputs a store cannot work without are its `type Config`, passed to `connect`, so a store never exists half-configured; optional extras may be builder methods. Components take the store, not a connection. No tuple-arity impls or macros: collecting APIs chain calls over plain data.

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
          let (db, _clock) = proof.into_parts();
          Self { db }
      }
  }
  ```
- The pre-prefix shapes live frozen in each domain crate's `legacy` module, never here.
- Claim, renew, complete, lease takeover, and mail try-claim writes need owner, token, or timestamp fences. Never create a race with a read-then-write sequence.
- Retry only errors backed by driver evidence and safe replay semantics. Do not blindly replay non-idempotent writes or work that already produced external side effects. `DatabaseErrorKind::ConnectionLost` (socket closed or broken by `io::ErrorKind`, never message text; `PostgreSQL` `57P01`–`57P03`; `MySQL` `1053`, `4031`) stays outside `is_transient_locking` and `DbError::is_retryable`: the statement in flight may have run. A caller whose writes are idempotent opts in (the audit writer, whose entries carry idempotency keys). `ReadOnly` (a server that refuses writes: `25006`, `1290`, `1836`, `SQLITE_READONLY`) is the one table of those codes in Forge (#457): writers match the kind, never codes of their own. It is not retried here; `tests/read_only.rs` (set `read-only`) triggers it on `PostgreSQL` and `SQLite`. Add a `MySQL` error number to `ConnectionLost` only with a test in `tests/connection_lost.rs` (set `connection-lost`) that triggers it for real (`57P02`/`57P03` are classified by their SQLSTATE class alone; `57P01` is triggered there). `DbErr::Conn` and `DbErr::ConnectionAcquire` (no statement ran) are always `DriverStage::Connect` (`DriverError::new`), which `DbError::is_retryable` retries; `retry::with_retry` retries exactly what it allows.
- Transaction diagnostics capture the real caller before entering async execution, preserve operation ancestry, and report phase/outcome/timing without raw callback errors or SQL. A dropped future has unknown durable outcome; observability must not alter transaction or retry control flow.
- Every write transaction begins through `transaction::begin` (`with_transaction`, `with_transaction_retry`, `with_effects` use it), which starts `SQLite` transactions with `BEGIN IMMEDIATE`; read snapshots stay deferred and read-only. Don't add another write-transaction entry point that skips it. `begin` and the crate-private `begin_read_snapshot` both go through `BeginTransaction`, which keeps beginning a transaction on a connection cancellation-safe; never call `SeaORM`'s `begin*` elsewhere.
- `clock::Clock` is the one way Forge and products read the wall clock (#286, #404). A store reads only the `Clock` it gets from `Verified::into_parts` (the handle set once on `ForgeReady`): `now(&held)` after a lock witness (`Locked`, from a locking read or `ensure_locked`, or a store's own type mapped with `Locked::map`), `Inserted::stamp` for a row it just inserted (it runs in the transaction the `Inserted` keeps, so never give it a transaction parameter; its failure is a `StampError`: a row was written), or `now_unlocked(WaitBound)` where no lock precedes the reading. Never give a store method a clock or time parameter, never add a `Deref` or an accessor for the `TimeSource` inside a `Clock` (`Clock::new` is its one constructor), never make `LockedOne::Absent` or `Inserted` a `Held`, and never build a witness outside `lock`. `Clock::read` is the one `TimeSource::now` call in this crate (exemption 1 of #404). `one_for_update` / `all_for_update` take `&impl InTransaction`. `ensure_locked` must never change an existing row (on `MySQL`, `ON DUPLICATE KEY` matches any unique key, so the update is `key₀ = table.key₀`, never `VALUES(key₀)`, and the locking read by `key` refuses a placeholder that took another key). `insert_locked` must never let a taken key end the transaction (no plain `INSERT` on `PostgreSQL`) and must never decide insert-or-conflict from `MySQL`'s affected rows on a table with a given key (sqlx sets `CLIENT_FOUND_ROWS`); `tests/lock_witness.rs` (set `lock-witness`) pins both on every backend. `lock::KeyOrdered` is the one way to write several rows in every crate (#543; clippy's `disallowed_methods` refuses sea-orm's bulk writes through Forge-local entries in `clippy.toml`, and every remaining site carries an `#[expect]` with its reason, `pending #543 PR2|PR3: …` for the ones still to convert): it reads the keys without a lock, sorts them, and writes one full primary key at a time (`FOR UPDATE SKIP LOCKED` first with `skip_locked`); never turn its writes into one `IN` list or range statement, and never reuse the select's unlocked filter as the recheck implicitly. `tests/key_ordered.rs` (set `key-ordered`) pins opposite-order writers queueing, `SKIP LOCKED` and the recheck under the lock on `PostgreSQL` and `MySQL`.
- A function that must run inside the caller's transaction (every `_in` method, the lease fence) takes `txn: &impl InTransaction`. `InTransaction` stays sealed to `DatabaseTransaction` and `TransactionRef`; `TransactionRef` never gains `TransactionTrait`, `TransactionSession`, `Deref` or an accessor for the transaction it borrows.
- `DbError` follows the root AGENTS.md "Error types" (#307). A driver failure is wrapped in `DriverError` (#305): its `Display` and `Debug` print only structured signals (the `DatabaseErrorKind`, the stage, the SQLSTATE or native code), its `source()` is `None`, and the raw `sea_orm::DbErr` is reachable only through the `driver()` accessor documented "never log". Never put driver text, a URL or SQL into a `DbError` variant, `Display` or `Debug`, and never redact by string replacement. Startup failures are a `DbOpenError` (configuration, connection, server), runtime failures a `DbError` (#611); configuration refusals are `DbConfigProblem` variants, never text. Both enums are `#[non_exhaustive]` with a `kind()`: classify a new variant in `kind()`, and never make products match variants. Classification methods state facts derived from driver signals, never from text, and there is one retry API; whether to retry is the caller's decision (R5).
- Product errors from transaction callbacks return unchanged. Begin, commit, and rollback failures define the Forge DB boundary, and rollback failure must not replace the original callback error.
- SQL text runs through `ExecuteSql` (`sql.rs`, #191), so the query metrics see it: `execute_sql` (the prepared path, recorded by the connection's own callback) by default, `execute_unprepared_sql` (records into the recorder it is given) only for what the prepared-statement protocol refuses (`PostgreSQL`/`MySQL` scripts of several statements, `MySQL`'s `LOCK TABLES`, `CREATE TRIGGER` and other statements refused with error 1295). `sql.rs` holds the one call of `ConnectionTrait::execute_unprepared`, apart from `TransactionRef`'s forwarding `ConnectionTrait` impl; never add another. `tests/execute_sql.rs` (set `execute-sql`) pins both paths on every backend.
- Query helpers accept allowlisted columns or typed inputs, never arbitrary field strings that can be concatenated into SQL.
- The supported servers are checked once, in `DatabaseOpen::open` (`connection/server.rs`, #536): `MySQL` 8.0.19 or later, never `MariaDB` (its `-MariaDB` suffix or its Aria engine), and an unreadable version is refused too; the refusals are typed `DbError` variants carrying `ServerVersion` numbers, never the server's text. A new minimum (or a `PostgreSQL` one) changes that module, its docs and `tests/server_version.rs` (set `server-version`) together.
- Handle PostgreSQL, MySQL, and SQLite dialect differences explicitly. Passing only an in-memory SQLite test proves very little about cross-backend correctness.

## Lock-Wait Tests

`testing::lock_wait` (`test-support`, #270) is the one lock-wait probe; Forge tests and products use it, never a copy.

- Key the probe by the contender's own session: give the contender a pool of exactly one connection, take `Session::of` before the contended work starts (the work then holds that connection), and `wait_for_lock_waiter(observer, &[session], &mut contender, what)`. `Session::of` and `short_lock_waits` refuse a pool of more connections. Several contenders get a pool each and are waited for together. There is no database-wide count of waiters.
- The contender is the future itself or its `JoinHandle`; a `Scenario` task is joined in a task of its own (`tokio::spawn(task.join())`; a `spawn_local` task through `tokio::task::spawn_local(task.join())` inside its `LocalSet`). The probe panics with `LockEvidence` (5 s in and at the failure) when the contender finishes first or never waits within 30 s.
- On `MySQL` it reads only `performance_schema.data_lock_waits` (row locks) and `metadata_locks` with `PENDING` (`LOCK TABLES`, DDL), through `threads.PROCESSLIST_ID`; never `information_schema.innodb_trx` or `sys.innodb_lock_waits`, whose cache serves a stale snapshot to polls under 100 ms apart. `scripts/ci/check-lock-wait-views.py` refuses those views in any other `.rs` file.
- `SQLite` has no session (`Session::of` is `None`): it contends at `BEGIN IMMEDIATE`, and a test shows that with `short_lock_waits` and `assert_contends` instead.
- A contender that must fail fast uses `short_lock_waits` (both `MySQL` timeouts: `innodb_lock_wait_timeout` for rows, `lock_wait_timeout` for metadata locks) and `assert_contends` (a retryable `LockTimeout`, and an attempt that succeeds fails). A transaction-level `SET LOCAL` stays inline in its test.
- `tests/lock_wait.rs` (set `lock-wait`) pins the probe on `PostgreSQL` and `MySQL`; the `SQLite` side is the module's unit tests.

## Statement Counts

`testing::statement_log` (`test-support`, #449) is the one way a test asserts which statements a store call runs: `StatementLog` as the handles' metrics recorder, `clear()` after setup, `take()` after the call. It counts statements, not round trips: `BEGIN`/`COMMIT`, unprepared SQL without a recorder and the pool's ping are missing (its module docs list them). A change that claims fewer round trips asserts the statements before and after; never write another recording `DbMetricsRecorder` for that.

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
# Each backend alone and none (#293): tests and Clippy, then the isolated consumer builds.
uv run scripts/ci/crate-test-plan.py --run aster_forge_db backend-sqlite backend-postgres backend-mysql backend-none
uv run scripts/ci/crate-test-plan.py --run aster_forge_db backend-sqlite-isolated backend-postgres-isolated backend-mysql-isolated backend-none-isolated
# `rustls` and `native-tls` exclude each other: never `--all-features`; check each backend.
cargo clippy -p aster_forge_db --all-targets --features test-support -- -D warnings
cargo clippy -p aster_forge_db --all-targets --no-default-features --features native-tls,test-support -- -D warnings
cargo test -p aster_forge_db --test release_guard -- --ignored   # after touching build.rs
# PostgreSQL and MySQL containers (needs Docker, e.g. DOCKER_HOST for OrbStack):
cargo test -p aster_forge_db --features database-container-tests --test forge_store_backends
# The lock-wait probe and lost connections (the latter also starts and shuts down a throwaway MySQL):
uv run scripts/ci/crate-test-plan.py --run aster_forge_db lock-wait connection-lost
```

`ForgeStore` or schema-check changes also require the PostgreSQL/MySQL container tests (`forge_store_backends`, the last command above) or consumer tests through a local patch. Concurrent-claim tests must prove one winner, no update on fence mismatch, expired takeover, and completion postconditions.
