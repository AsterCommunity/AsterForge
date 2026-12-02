# Changelog

## [Unreleased]

### Migrations

This release introduces the Forge migration history `aster_forge_migrations`,
run by `aster_forge_db_migration::run_product_migrations` before the product's
own migrations. Its entries (see the crate docs for the table shapes):

- `m20261202_000100_runtime_leases` (always) — `aster_forge_runtime_leases`.
- `m20261202_000101_scheduled_tasks` (`scheduled-task`) — `aster_forge_scheduled_tasks`.
- `m20261202_000102_mail_outbox` (`mail-outbox` / `mail-outbox-native-tls`) —
  `aster_forge_mail_outbox`, including the supersede key, correlation id and claim token
  columns (#149, #158).
- `m20261202_000103_audit_logs` (`audit-log`) — `aster_forge_audit_logs`, including the
  indexed correlation id column (#158).
- `m20261202_000104_system_config` (`system-config`) — `aster_forge_system_config`.

Products adopting it add one import migration per legacy table (see
**Forge-owned tables in their own history**). The adoption release needs a hard
cutover: stop old instances before the new one migrates. (#139)

### Added

- **Forge-owned tables in their own history (breaking)** — Forge's
  infrastructure tables carry the `aster_forge_` prefix (`aster_forge_runtime_leases`,
  `aster_forge_scheduled_tasks`, `aster_forge_mail_outbox`, `aster_forge_audit_logs`,
  `aster_forge_system_config`; indexes `idx_aster_forge_*`; every identifier
  within PostgreSQL's 63 bytes, checked by a test). `ForgeMigrator` creates each
  in its final shape and records its entries in its own history table,
  `aster_forge_migrations`. `run_product_migrations::<Migrator>(&db, &options)`
  runs `ForgeMigrator`, then the product Migrator, under one cross-process lock,
  then `verify_forge_migrations_applied(&db)`. Products no longer list Forge
  entries: `forge_migrations()` and the "last line forever" and "no dependency
  on Forge tables" rules are gone; product migrations may rely on the Forge
  tables existing, through Forge's stores and import helpers only. Before
  anything runs, the Forge history is classified (`inspect_forge_history`):
  - `Empty` runs everything;
  - `Current` runs what is pending;
  - a history with entries this build does not know fails with
    `ForgeMigrationsError::UnknownHistory`, advising an upgrade from a
    supported release line or a backup restore.
  `ForgeMigrationsPending` now lists only `not_applied`. Each table joins
  through its feature (`scheduled-task`, `mail-outbox`, `audit-log`,
  `system-config`); disabling one after it ran is refused as an unknown
  history. Forge squashes its list into a baseline at 1.0.
  Migrations are history, entities are current state:
  - Each entry is a module of `aster_forge_db_migration` with its own frozen
    DDL.
  - `aster_forge_db` has no DDL and no migration names. Its `create_*`/`drop_*`
    builders, the per-table constants and the `FORGE_*_MIGRATION` names are
    gone.
  - Every table, column and index name lives in `aster_forge_db::schema`
    (hidden; used by the entries, so a rename fails to compile).
  - A schema change is an entity change plus a new entry in the same PR. On
    all three backends a test checks that the final migrated schema equals the
    entities, plus a facade round trip; it checks final-schema consistency only
    and cannot tell a new entry from an edited shipped one, so shipped entries
    staying unchanged is a review rule until the schema snapshot gate (#169). Unit tests pin each entity's table and columns to `schema`.
  - Entities declare the column lengths and defaults of the DDL.
  - Runtime lease ids and scheduled task ids, namespaces and names compare byte for byte on MySQL
    (`utf8mb4_0900_bin`).
  - `RuntimeLeaseStoreError::SchemaOutdated` now carries an
    `aster_forge_db::SchemaGap` naming the missing table or columns. It checks
    every column the store uses and names no migration.
  - A runtime-only consumer depends on `aster_forge_db` alone; CI checks that
    no table feature pulls in the migration crate or `sea-orm-migration`.
  (#139)
- **Frozen legacy builders and importers (`legacy`, to be deleted at 1.0)** —
  `aster_forge_db_migration::legacy` keeps the pre-prefix builders, names and
  constants that products' shipped migrations call, byte for byte (a test pins
  their SQL on every backend). Products change only the import path from
  `aster_forge_db::` to `aster_forge_db_migration::legacy::`. A product adopts
  the Forge tables with one product migration per legacy table:
  - `LegacyImport::{runtime_leases, scheduled_tasks, mail_outbox, audit_logs,
    system_config}()` with `.run(manager)` checks before changing anything and
    returns a typed `LegacyImportError` (`TargetMissing`, `ShapeMismatch`,
    `Conflicts`). It copies server-side with `INSERT … SELECT` in one
    transaction, verifies the counts (else rolls back: `CountMismatch`,
    `Incomplete`), moves the PostgreSQL sequence past the copied ids (never
    below 1, so tables with only ids below 1 or none import too), keeps stored
    `AUTO_INCREMENT` ids of 0 on MySQL (a statement-scoped
    `NO_AUTO_VALUE_ON_ZERO`), drops the legacy table last, and is idempotent
    (`NoLegacyTable`, `Imported { inserted, already_present }`). Column names
    are compared exactly on PostgreSQL, so a quoted case variant of an
    expected column is refused as unexpected rather than dropped with the
    table.
  - `.discard(manager)` drops short-lived state (leases, login flows, pending
    tokens) without importing it.
  The module is marked `TODO(v1.0.0)`: it is deleted once AsterDrive (0.9.0
  or 1.0.0) and AsterYggdrasil (0.1.0) have squashed their migration
  histories.
- **SQLite migration lock** — `with_migration_lock` starts the SQLite callback
  with `BEGIN IMMEDIATE`, so a second starter waits for the write lock (up to
  the busy timeout) instead of failing to upgrade its read lock.
- **FTS tables keyed by any integer column** —
  `sqlite_fts_up_statements_with_rowid(&config, rowid_column)` uses
  `rowid_column` as the FTS `rowid` in the backfill and all three triggers
  (validated like the other identifiers), so tables keyed by another integer
  column, such as `user_profiles.user_id`, can use the builder.
  `sqlite_fts_up_statements` keeps keying by `id` and its emitted SQL is
  unchanged (shipped migrations replay it). The new builder's update trigger
  fires on any change of the key or indexed text, including a key changed
  through the `rowid` alias, and re-keys the FTS row. Search identifiers may no
  longer be all digits, and SQLite FTS names may not start with a digit
  (MySQL full-text names still may). (#146)

- **Delayed and superseding mail sends (breaking)** — `aster_forge_mail::MailSendPolicy`
  (`IMMEDIATE` by default; `new(delay, MailSupersede::{Never, ReplaceUnsent})` or
  `superseding(delay)`, both returning `MailSendDelayTooLong` above `MAIL_SEND_DELAY_MAX`, one
  day) makes an outbox row due `delay` after enqueue and, in the enqueue transaction, moves every
  older pending or retry row with the same `MailSupersedeKey` (SHA-256 of the template code and
  the recipient normalized by `aster_forge_validation::email::normalize_email`) to the new
  terminal status `MailOutboxStatus::Superseded`, clearing its payload. The new row is due at the
  earlier of `now + delay` and the earliest replaced due time, so a burst of requests becomes due
  at most `delay` after the first one. Concurrent enqueues that cannot see each other are
  resolved by the dispatcher: the claim statement itself requires that no newer row with the key
  exists, and a refused row is superseded instead. A processing row whose claim went stale is
  superseded too when a newer row exists, so an outdated mail is not re-sent after the new one;
  in-flight rows are never touched. Enqueue locks the replaced rows before inserting, the claim's
  lock order, and a claim that hits a deadlock or lock timeout is skipped for the next pass.
  Migration notes for products:
  - Products use `aster_forge_mail_outbox` only through `MailOutboxDbStore` and `enqueue_mail_in`: the
    entity, active model and `Model` are crate-private. `aster_forge_db::enqueue_mail_in(txn, ..)`
    takes a `&DatabaseTransaction` (an autocommit connection no longer compiles) and, with
    `MailOutboxDbStore::enqueue`, replaces `create_mail_outbox_row(db, ..)`. `dispatch_due`'s
    `deliver` callback receives a `MailOutboxMessage` (id, template, recipient, payload, attempt
    count, correlation id) instead of `mail_outbox::Model`, and `MailOutboxEnqueued` exposes
    `id()`, `due_at()` and `superseded` instead of the row. `MailOutboxCreate` takes a `policy` and a
    `correlation_id` instead of `next_attempt_at`.
  - `MailOutboxDbStore::claim(id, now, stale_before)` replaces `try_claim`, reads the row's own
    supersede key and returns `MailOutboxClaim<MailOutboxClaimFence>`.
    `mark_sent` / `mark_retry` / `mark_failed` take that fence (row id plus a random
    `claim_token` written by each claim), so a claim that went stale and was taken over cannot
    overwrite the new owner's state, even when both claims share a timestamp.
  - `dispatch_mail_outbox` is generic over the claim token: the claim callback returns
    `MailOutboxClaim::{Claimed(token), Skipped, Superseded}` and the mark callbacks receive
    `&token` instead of a row id.
  - `MailOutboxDbStore::next_due_in(now, processing_stale_secs)` also reports when a processing
    row goes stale; `delete_finished_before(before)` deletes sent, failed and superseded rows by
    their terminal `updated_at`.
  - `MailOutboxEnqueued` reports how many rows were superseded, for internal use only.
    Per-address cooldowns are enforced by callers through the verification cooldown primitive,
    not by the outbox.
  - `MailOutboxDbStore::with_metrics` records `aster.mail.outbox.events{event, template}` right
    after each transition through the new `MetricsRecorder::record_mail_outbox_event(MailOutboxEvent,
    ..)`; labels never carry addresses.
  - `MailOutboxDbStore::new` and `AuditLogDbStore::new` are no longer `const fn`. (#149)
- **Audit log facade (breaking)** — products use `aster_forge_audit_logs` only through intention-level
  functions: the entity, active model and `Model` are crate-private and reads return
  `AuditLogEntry`. `record_audit_log(&DatabaseConnection, ..)` / `record_audit_log_in(&DatabaseTransaction, ..)`
  and `record_audit_logs` / `record_audit_logs_in` replace `create_audit_log_row`,
  `create_audit_log_requests` and `create_audit_log_rows`; `AuditLogDbStore::record` /
  `record_many` replace `create` / `create_many_requests`, and `create_many(Vec<ActiveModel>)` and
  `AuditLogCreate::into_active_model` are gone. Admin listings that paged with their own SeaORM
  query use `find_audit_logs_page(db, &AuditLogFilters, AuditLogOrder, limit, offset)` (or
  `AuditLogDbStore::find_page`), which returns `AuditLogPage { items, total }`. `AuditLogFilters`,
  `AuditLogSort` and `AuditLogOrder` serve listings and exports alike.
- **Request correlation ids for mail and audit entries (breaking)** —
  `aster_forge_utils::correlation::CorrelationId` (1–64 bytes of `[A-Za-z0-9._:-]`, from
  `generate()` or an opaque upstream id, never user data) links the records of one event chain.
  Outbox rows store an optional correlation id, `MailOutboxDispatchContext::correlation_id` hands
  it to the sent and failed audit hooks (it survives retries; a superseding row keeps its own),
  and `AuditLogCreate::correlation_id` / `AuditLogQuery::correlation_id`
  (`Option<&CorrelationId>`) / `AuditLogFilters::correlation_id` store and filter it on
  `aster_forge_audit_logs`. No IP, user agent or actor is copied into the outbox or onto mail entries.
  Products that build `AuditLogCreate`, `AuditLogQuery`, `DispatchStats` or
  `MailOutboxDispatchContext` with struct literals add the new fields. (#158)
- **Mail outbox and audit columns, schema checks and legacy mail import** —
  `aster_forge_mail_outbox` gains `supersede_key`, `correlation_id`, `claim_token` and
  `idx_aster_forge_mail_outbox_supersede`; `aster_forge_audit_logs` gains `correlation_id` and
  `idx_aster_forge_audit_logs_correlation_created_id`. All are nullable `varchar` keys compared
  byte for byte (`utf8mb4_0900_bin` on MySQL, so `req-A` and `req-a` are two ids), created by
  the tables' own entries. The stores check every column they use once and fail with the new
  `DbError::SchemaOutdated(SchemaGap)` (`is_schema_outdated()`; products matching `DbError`
  exhaustively need one more arm); `MailOutboxDbStore::verify_schema`,
  `AuditLogDbStore::verify_schema` and `verify_audit_log_schema` fail fast at startup, and
  `AuditWriter::start` now runs that check and returns `AuditWriterStartError`.
  `LegacyImport::mail_outbox()` imports pending, retry, sent, failed and superseded rows unchanged
  (the new columns `NULL`) and drops `processing` rows, whose delivery a stopped instance left
  unknown; the count check excludes them and the import logs how many it dropped (info). Users
  whose mail was mid-send request it again. Upgrade in a maintenance window so few rows are in
  flight. `LegacyImport::audit_logs()` imports every row with a `NULL` correlation id.
- **Idle backoff for scheduled pollers and quieter outbox logs (breaking)** —
  `ScheduledRuntimeTaskGroup::scheduled_with_idle_backoff` doubles the wait of a scheduled task
  while its classified outcome is idle (up to an idle cap), returns to the base interval on
  activity and waits `max(base, 5 s)` after a failure or panic; the wait is measured from the end
  of the task body, read once per firing and also written as the catalog row's next due time.
  `BackgroundTaskDispatchIteration::with_next_due_at` takes an absolute `tokio::time::Instant`
  that lets an idle pass wake up for known future work (never below the base interval, no
  jitter), also honoured by `run_dispatch_worker`; `BackgroundTaskDispatchBackoff::wait_from`
  computes a wait from a given start. `DispatchStats` gains `superseded` and `next_due_at`, and
  `DispatchStats::dispatch_iteration()` (feature `runtime-component`) classifies a pass. The
  outbox dispatcher no longer logs an empty poll, replaces its per-row debug lines with one
  summary per active pass and keeps per-row warnings and errors. (#100)
- **Streaming, formula-safe audit CSV export** — `aster_forge_audit`'s new `csv-export` feature
  adds `csv_export::AuditCsvExport`: a schema check, a snapshot-bounded keyset scan
  (`aster_forge_db::audit_log_export_snapshot` / `find_audit_log_export_page` with
  `AuditLogFilters` and `AuditLogOrder`) run inside one read snapshot transaction
  (`aster_forge_db::transaction::begin_read_snapshot`), so a row with a smaller id committed after
  the export started never appears, a row limit checked before any byte is produced, and one
  encoded chunk per page. Cells are typed (`AuditCsvCell`), so every text cell
  is formula-neutralized (`=`, `+`, `-`, `@`, tab, CR, LF and their full-width forms get a `'`
  prefix, also after leading whitespace) and quoted when it contains a comma, semicolon, tab,
  quote or line break; integers and RFC 3339 timestamps bypass it. `AuditCsvColumn`
  fixes the base header names, `AuditCsvBaseRows` redacts detail JSON keys by a product
  predicate (invalid JSON is omitted), and products add columns and labels through
  `AuditCsvRows`. An optional UTF-8 byte order mark is available. (#143)
- **Structured system config errors (breaking)** — `system_config` store
  failures that products map to API errors are now `DbError::SystemConfig`
  carrying a `SystemConfigError` (`KeyNotFound`, `SystemKeyDeletionForbidden`,
  `UnregisteredSystemKey`, `KeySpellingConflict`) with the requested key as
  data, read through `DbError::system_config_error()` and
  `SystemConfigError::key()`. They were `DbError::NonRetryable(String)`, so
  products parsed the key out of `config key '{key}' not found`, which broke on
  keys containing quotes. The display text keeps the `non-retryable error:`
  prefix and the `config key '…'` / `cannot delete system configuration`
  phrases for logs (the deletion message now names the key); the errors stay
  non-retryable. Products that match `DbError` exhaustively need
  one more arm.
- **Atomic cache counter (breaking for `CacheBackend` implementors)** —
  `CacheBackend::increment(key, delta, ttl_secs) -> Option<u64>` atomically
  adds to a counter and returns the new value. The TTL applies only when the
  call creates the key (a counter's window starts at its first increment and
  is never extended); `None` uses the default TTL and `Some(0)` retains
  nothing. Values stay within `0..=i64::MAX` (`MAX_COUNTER_VALUE`): overflow,
  a non-integer value or a key of another Redis type returns `None` and leaves
  the key unchanged. Redis runs one Lua script (plain `EVAL`, returning the
  value as a string so Lua doubles cannot round it); memory uses moka's
  per-key compute. Outages and command errors count in the local fallback like
  other writes, rejected values do not. `parse_counter` reads counters back.
  The method has no default, so wrappers and test fakes must implement or
  forward it (AsterDrive's two test fakes are the only product
  implementations). The contract runs on memory and a real Redis
  (`tests/increment_contract`).
- **Login failure backoff** — `aster_forge_auth`'s new optional
  `login-backoff` feature adds `LoginBackoff`, a shared primitive for product
  login entry points (`check` / `record_failure` / `record_success`) that
  replaces the copies in AsterYggdrasil and AsterDrive. A bucket is the
  normalized identifier plus the client source (`LoginBackoffKey`; IPv6 by
  /64, IPv4-mapped IPv6 as IPv4), so one source is slowed per identifier but
  cannot lock the owner out from other sources; a success resets only its own
  source. The default `LoginBackoffPolicy` backs off 2/4/8/16/32/60 s from the
  third failure in 15 minutes. State lives in `aster_forge_cache` (memory or
  Redis): each failure is one atomic `CacheBackend::increment` of a counter for
  the current window-long epoch of an injected `Clock`, so concurrent failures
  are all counted exactly; a failure counts during its own epoch and the next,
  so a source failing at the cap stays there across windows (the next epoch is
  read too, for instances with skewed clocks). The backoff deadline is one
  key, so `check` is a single read; `retry_after` is clamped to the policy's
  maximum delay. Policies bound the threshold, the doublings and the durations
  (30 days). The backoff fails
  open on cache errors, an invalid clock or cancellation.
  `LoginBackoff::disabled()` and a no-op cache always allow. Products keep source extraction (`aster_forge_middleware::client_ip`
  with trusted proxies), ordering, what counts as a failure and 429 rendering.
  `login-backoff-redis-tests` runs the same contract against a Redis
  container. (#125)
- **Transaction side effects** — `transaction::with_effects` runs a transaction
  whose callback records side effects in a product-owned `TransactionEffects`
  collector, then applies them exactly once with the `TransactionOutcome`
  (`Committed`, `CommitOutcomeUnknown`, `RolledBack`): idempotent follow-ups such
  as cache invalidation run when the commit may have succeeded, irreversible
  ones only after a confirmed commit. Dropping the future before the
  transaction ends is logged.
  `with_effects_retry` adds bounded retries with a fresh collector per
  attempt, each finished with that attempt's outcome; an unknown commit
  outcome is never replayed.
- **Commit failure injection** — The `test-support` feature exposes
  `transaction::test_support::fail_commit`, which makes a real SQLite or
  PostgreSQL COMMIT fail through a deferred foreign key so products can test
  their effects and error handling for an unknown commit outcome without
  changing repository signatures.
- **Deterministic interleavings for race tests** — `pause_point!("name")`
  marks a step in async production code where a race test can stop an
  operation. Without the `test-support` feature it expands to a compile-time
  name check only, so release builds contain no code and gain no dependency.
  With the feature, `interleave::Scenario` arms points, spawns labelled tasks, waits until a task
  is paused at a point (`PausePoint::reached`), lets other hits through
  (`pass`) and releases the paused one, so a test can force "A reads, B writes,
  A writes" instead of relying on sleeps. Points are scoped to the scenario
  through a Tokio task-local, so parallel tests never see each other's points.
  The test's waits (`reached`, `join`) are bounded and fail with an error
  naming the point or task and listing the paused tasks; a paused task itself
  waits for the test. `reached` fails at once when no task is running, and
  `join` tells completion, cancellation (`TaskCancelled`) and panics
  (`TaskPanicked` with the message) apart. Composes with `fail_commit` for
  "unknown commit outcome, then a concurrent write" scenarios.
- **Release builds refuse `test-support`** — `aster_forge_db` now has a
  build script that fails any build whose Cargo `PROFILE` is `release` (the
  `release` and `bench` profiles and every profile inheriting from `release`)
  while `test-support` is enabled, directly or through
  `database-container-tests`. A product that enables the feature in normal
  `[dependencies]` instead of `[dev-dependencies]` would otherwise ship live
  pause points and commit-failure injection through feature unification. The
  error names the feature and points at
  `cargo tree -e features -i aster_forge_db`. Release-profile test runs set
  the test-only escape hatch `ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1`
  (exactly `1`; changing it reruns the check). Dev-derived profiles are not
  guarded; aster-automation's dependency-graph guard covers them.
- **Read snapshots** — `transaction::with_read_snapshot` /
  `begin_read_snapshot` run several reads against one committed snapshot
  (`REPEATABLE READ READ ONLY` on PostgreSQL/MySQL, a WAL read transaction on
  SQLite) and always release it with a rollback.
- **Backend-aware row locking** — `lock::LockingSelect` (`one_for_update`,
  `all_for_update`, `for_update_on`) applies `FOR UPDATE` on PostgreSQL/MySQL
  and relies on the single-connection SQLite writer otherwise.
- **Prometheus scrape Basic auth** — `aster_forge_middleware` gains a
  `metrics-auth` feature with `actix::metrics_auth::MetricsBasicAuth` and
  `MetricsBasicAuthMiddleware`, the
  complete scrape-credential mechanism previously hand-written in AsterDrive
  and AsterYggdrasil. One instance per process owns a private
  `PasswordHashRuntime`, verifies with `try_verify_password` (a saturated
  budget fails closed with a `WARN`, never queues), checks the password before
  the username, and answers every rejection with the same empty `401`,
  `WWW-Authenticate: Basic realm="<product realm>"` and `no-store`; accepted
  responses are forced to `no-store` and a disabled configuration is a
  passthrough. Parsing accepts exactly one `Authorization` header with a
  case-insensitive `Basic` scheme followed by one or more spaces, at most 8192 header bytes, 256 username
  bytes and 4096 password bytes, and rejects non-UTF-8 payloads and control
  characters. The checker is registered once per process as
  `web::Data<MetricsBasicAuth>` and the middleware reads it from app data like
  the scrape resource reads its provider; a missing registration fails closed.
  Products keep their configuration schema, realm and route wiring
  (`prometheus_resource(path).wrap(MetricsBasicAuthMiddleware)`) and delete
  their local `MetricsAuth`. The feature does not select an `aster_forge_auth` JWT
  backend; the product's dependency graph must. The Actix service template
  now validates `[observability]`, mounts the scrape route only when
  `observability.prometheus.enabled` is set and wraps it with the checker.
- **Idempotent task ensure** — `aster_forge_tasks::ensure_active_task` freezes
  the request-path contract that AsterDrive (`ensure_thumbnail_task`) and
  AsterYggdrasil (`ensure_texture_preview_task`) hand-wrote: the latest task
  for a target in `Pending`/`Processing`/`Canceling`/`Retry` yields
  `AlreadyActive` and wakes consumers, `Failed` yields `PreviouslyFailed`
  without a rebuild, and no task, `Succeeded` or `Canceled` enqueues and wakes.
  Lookup, enqueue and wakeup are injected closures over the product's own
  table; products map their status through `LifecycleTaskRecord` into
  `TaskLifecycleState`. A dedupe-key collision is reported by the enqueue
  closure as `TaskEnqueueOutcome::Deduplicated(holder)` and classified by the
  holding row, so a first-request race resolves to one `Enqueued` and one
  `AlreadyActive`; a key still held by a `Succeeded`/`Canceled` row surfaces
  as `DedupeKeyHeld` instead of a silent no-op.
- **SeaORM lint list** — `clippy.toml` disallows raw transaction
  begin/commit, `lock_exclusive` and `DbErr::sql_err`, naming the Forge
  replacement for each. The block is managed by aster-automation's shared
  clippy contract, which distributes it to products gated by their locked
  `aster_forge_db` version; raw uses opt out with
  `#[expect(clippy::disallowed_methods, reason = "...")]`.

- **Runtime lease fencing** — A leader whose renewal stalls can no longer keep
  acting unchecked after another instance takes over (#124).
  - *Local deadline*: every acquisition or renewal sets a deadline on the
    monotonic clock (request sent + TTL − safety margin). Once it passes
    without a successful renewal, the supervisor cancels the workload token
    and stops the workload without waiting for the pending renewal call.
    `RuntimeLeaseConfig::safety_margin` (and
    `LeasedScheduledRuntimeConfig::lease_safety_margin`) defaults to one fifth
    of the TTL and is reduced when it would expire a healthy leader before its
    next renewal. Renewals are scheduled from the previous send, an
    acquisition that returns after its own deadline starts no workload, and
    one that returns during shutdown is released. The derived renew
    interval's one-second floor never exceeds half the TTL, and an explicit
    interval above three quarters of the TTL is replaced by half the TTL.
    Shutdown arriving while a deadline-stopped workload is stopping still
    releases the lease. Cancellation stays cooperative: the scheduled runner
    checks the token before and after claiming, a firing claimed after
    cancellation is released (keeping `next_run_at`) so the next leader can
    run it at once, but cancellation and task admission are not strictly
    exclusive; task bodies observe `group.shutdown_token()`. The scheduler
    stops reporting ready when a renewal is abandoned.
  - *Fencing token*: every acquisition increments a lease generation; renewal
    never does and release keeps it. Workloads receive a `RuntimeLeaseFence`
    (`ScheduledRuntimeTaskGroup::lease_fence()`, and as the second argument of
    the `run_runtime_lease_supervisor` / `run_leased_background_tasks` start
    closure). `aster_forge_db::check_runtime_lease_fence(txn, &fence)` locks the
    lease row inside the caller's transaction and returns
    `RuntimeLeaseFenceError::Superseded` once another acquisition has
    happened, so destructive tasks such as blob cleanup roll back instead of
    racing the new leader. The docs state what the lease does and does not
    guarantee.
  - *Schema*: the Forge migrator creates `aster_forge_runtime_leases` with the
    64-bit `generation NOT NULL DEFAULT 0` column (see **Forge-owned tables in
    their own history**). `RuntimeLeaseDbStore` verifies the schema on first use (or through
    `verify_schema()`) and fails with
    `RuntimeLeaseStoreError::SchemaOutdated` naming the missing Forge
    migration instead of degrading. During the rollout old nodes acquire
    without bumping the generation and delete the row on release (restarting
    generations at 1), so before relying on fence checks: run the migrations,
    finish the rollout, and stop and drain leased tasks started during the
    mixed-version window, using only freshly acquired fences afterwards. An
    acquisition past its deadline is released and the supervisor backs off;
    a generation at `i64::MAX` is refused (`GenerationExhausted`) instead of
    being reissued.

### Changed

- **Rust CI builds every crate's rustdoc as docs.rs does** —
  `scripts/ci/docs-rs-rustdoc.py` runs `cargo doc --no-deps` with each crate's
  `[package.metadata.docs.rs]` features and target and `-D warnings`, as part of
  `Required Rust CI` for the selected crates and for all crates in full
  validation. The `aster_forge_tasks` ensure contract (state matrix and dedupe-key
  lifecycle) moves from the private module docs onto `ensure_active_task`, where
  docs.rs shows it; `EnsuredTask::DedupeKeyHeld` no longer links to a private
  item. (#160)
- **PR-time documentation check** — `Docs Check` builds the documentation site
  (links and routes) on pull requests touching `docs/**`, the Cargo manifests or
  the docs workflows, and PR Gate waits for it.
- **API reference moves to docs.rs** — the documentation site no longer
  builds or hosts its own rustdoc; the crate overview
  (`https://forge.docs.astercosm.com/crates/`) and every crate guide link to
  `https://docs.rs/<crate>`, which documents the version a product actually
  depends on. Old `/crates/rustdoc/...` links redirect to docs.rs. Crates whose
  API sits behind features declare `[package.metadata.docs.rs]`, so docs.rs
  shows the feature-gated API from their next release: `all-features` where the
  features are compatible, one JWT backend for `aster_forge_auth` and
  `aster_forge_middleware`'s `metrics-auth`, one TLS backend for
  `aster_forge_mail` and the other rustls/native-tls crates, and the Windows
  target for `aster_forge_cloud_files_windows`. (#160)
- **Documentation site moves from VitePress to Astro Starlight** — same
  domain and page paths (now with a trailing slash; old extensionless and
  `.html` links still resolve), with Pagefind search, both locales, and a build
  that validates links and routes.
- **The service template migrates through Forge** — the generated migration
  crate no longer has a foundation migration that builds the Forge tables; its
  Migrator lists only the service's migrations, the four table features are
  enabled, and startup and tests call `{crate}_migration::run`, which wraps
  `run_product_migrations` with the service's lock namespace. The migration
  CLI's `status` lists both histories. (#139)
- **CI lints feature-gated code** — the per-crate job also runs stable Clippy
  with `--all-features` (except `aster_forge_auth`, whose exclusive backends
  `rust-auth.yml` lints one by one), and `aster_forge_db_migration` runs its
  feature-gated table migration tests. Code that compiled only with
  non-default features was previously linted weekly at best. (#130)

- **Log-safe validation errors (breaking, error text)** —
  `aster_forge_validation::ValidationError` no longer embeds the validated
  input: email-policy domain errors drop the domain/email text, filename
  errors drop the forbidden character, and display-text limits now say
  "bytes". Errors carry a closed, serializable `ValidationErrorKind`
  (`empty`, `too_short`, `too_long`, `control_char`, `whitespace`,
  `non_ascii`, `forbidden_char`, `reserved_name`, `malformed`) through
  `kind()` and a field label through `field()`. `ValidationError::new` now
  takes the kind and field. Raw input is attached only explicitly with
  `with_input()` and read through the UI-only `input()`; `Display` and
  `Debug` never show it. `EmailPolicyList::from_items` attaches the rejected
  item that way. Products that matched message text (AsterYggdrasil's
  `local_email_policy` classifier) switch to `kind()`.
- **Log-safe config value parsing (breaking, error text)** —
  `parse_string_array_config_value`, `ConfigValue::from_storage` (and so the
  `from_storage_lossy` read, presentation and audit paths), the legacy-array branch of
  `parse_single_string_enum_selection` and `parse_string_enum_set_selection`
  no longer wrap `serde_json` messages or quote entries. They report the key
  and the shape problem: invalid JSON with its line and column, the JSON type
  found instead of an array, the index and type of the first non-string
  element, or the index of an unknown or duplicate enum entry.
- **Validation and config release intent** — Advance `aster_forge_validation`
  from `0.1.0-alpha.1` to `0.1.0-alpha.2` and `aster_forge_config` from
  `0.1.0-alpha.4` to `0.1.0-alpha.5`, and sync the workspace pins.
- **Cache crate release intent** — Advance `aster_forge_cache` from
  `0.1.0-alpha.4` to `0.1.0-alpha.5` for `CacheBackend::increment` and sync the
  workspace pin. `aster_forge_auth`'s `login-backoff` feature depends on it.
- **Auth crate release intent** — Advance `aster_forge_auth` from
  `0.1.0-alpha.5` to `0.1.0-alpha.6` for the new `login-backoff` feature and
  its optional `aster_forge_cache` dependency, now pinned in
  `[workspace.dependencies]` without default features. The `password`
  feature enables `aster_forge_crypto/password` itself, so `login-backoff`
  does not pull in Argon2. The workspace pin moves to `=0.1.0-alpha.6`;
  `aster_forge_middleware`'s `metrics-auth` feature inherits it and uses no
  login-backoff API.

- **Forge-owned migrations** — `aster_forge_db_migration` now owns the
  migrations of Forge's own infrastructure tables (see **Forge-owned tables in
  their own history**). It depends on `aster_forge_db` (`runtime-lease`) for
  the table schemas.
- **Scheduled task store contract (breaking)** — `ScheduledTaskStore` gains
  `release_scheduled_task_claim(&claim, now)`, which clears an unstarted claim
  under the completion ownership predicate (task id, owner id, claim
  timestamp) and keeps `next_run_at`; `ScheduledTaskDbStore` implements it as
  `release_claim`. Custom stores must implement it.
- **Runtime lease store contract (breaking)** — `RuntimeLeaseAcquire::Acquired`
  carries `{ generation }`; `RuntimeLeaseStore::renew` and `release` take the
  acquisition's `&RuntimeLeaseFence` (plus `now` for release) and must match
  its generation. `RuntimeLeaseConfig` gains the public `safety_margin` field.
  The supervisor's and `run_leased_background_tasks`'s start closures take
  `(CancellationToken, RuntimeLeaseFence)`. `RuntimeLeaseDbStore::release` now
  marks the row released (`expires_at` at the Unix epoch) instead of deleting
  it: the generation survives, any claimant takes over at once whatever its
  clock, and a renewal arriving after the release cannot revive it. Never
  delete `aster_forge_runtime_leases` rows by hand. `RuntimeLeaseDbStore`'s error type is
  now `RuntimeLeaseStoreError` (`SchemaOutdated` or `Database(DbError)`). Products that match
  `RuntimeLeaseAcquire::Acquired` directly (AsterDrive's tunnel owner) add
  `{ .. }`.
- **Runtime lease release intent** — Advance `aster_forge_runtime`
  `0.1.0-alpha.4` → `0.1.0-alpha.5` and `aster_forge_db_migration`
  `0.1.0-alpha.3` → `0.1.0-alpha.4` (Forge-owned migrations), plus the
  runtime/metrics exact-pin consumers so products never mix two runtime
  versions: `aster_forge_mail` `0.1.0-alpha.4` → `0.1.0-alpha.5`,
  `aster_forge_metrics` `0.1.0-alpha.5` → `0.1.0-alpha.6` and
  `aster_forge_observability` `0.1.0-alpha.5` → `0.1.0-alpha.6`. The lease
  changes in `aster_forge_db`, `aster_forge_audit`, `aster_forge_tasks`,
  `aster_forge_middleware`, `aster_forge_cache` and `aster_forge_auth` ship in
  the alpha.7 / alpha.7 / alpha.5 / alpha.7 / alpha.5 / alpha.6 versions those
  crates already advance to in this batch. Workspace pins and `Cargo.lock` synced with
  `forge-release sync`.
- **Dependencies** — Update `curve25519-dalek` to 5.1.0 (RUSTSEC-2026-0620,
  AVX-512 backend scalar multiplication bug, reached through
  `openidconnect`), raise `ipnet` to 2.12.3 and the release tool's
  `toml_edit` to 0.25.21, and refresh both lock files to the newest
  compatible versions. `generic-array` and `matchit` stay behind because of
  the MSRV and axum's exact pin.
- **Commit outcome classification (behavior)** — `transaction::commit` and
  `with_transaction` now report a commit failure that is not known to have
  rolled back as `DbError::CommitOutcomeUnknown`, like `with_transaction_retry`
  already did; previously they returned a plain database error, so callers
  could not tell a possibly committed transaction apart. Only deadlocks and
  serialization failures stay classified database errors.
- **DB crate release intent** — Advance `aster_forge_db` from `0.1.0-alpha.5`
  to `0.1.0-alpha.6` and its only runtime dependent `aster_forge_audit` from
  `0.1.0-alpha.5` to `0.1.0-alpha.6` (it pins the database crate exactly), and
  sync the workspace pin and `Cargo.lock`. No other in-workspace crate depends
  on either.
- **DB crate release intent (alpha.7)** — Advance `aster_forge_db` from
  `0.1.0-alpha.6` to `0.1.0-alpha.7` for the structured system config errors
  and for pause points with the interleaving scenario API,
  and `aster_forge_audit` from `0.1.0-alpha.6` to `0.1.0-alpha.7` because it
  pins the database crate exactly, so products never mix two `aster_forge_db`
  versions. Pins and `Cargo.lock` are synced with `forge-release sync`.
- **Actix rate limiting (breaking)** — Replace the GPL-licensed `actix-governor`
  adapter with Forge's `governor`-backed `RateLimitKeyExtractor`, shared
  `RateLimiterConfig` and Actix middleware. Migrate callers to the new helper
  names and `.wrap(RateLimit::new(&config))`; old `GovernorConfig` helpers are
  removed. The middleware supports body-transforming services, exposes
  `retain_recent()` for product maintenance, and preserves configured outer
  middleware behavior on rejection. Upgrade workspace `process-wrap` to 11,
  `syn` to 3 and Redis to 1.8.3.
- **Middleware crate release intent** — Advance `aster_forge_middleware` from
  `0.1.0-alpha.5` to `0.1.0-alpha.6`; no other in-workspace crate depends on it.
- **Observability validation** — `ObservabilityConfig::validate` checks that an
  enabled `prometheus.basic_auth` requires the Prometheus endpoint in one
  place instead of two; the rule and its message are unchanged.
- **Tasks crate release intent** — Advance `aster_forge_tasks` from
  `0.1.0-alpha.4` to `0.1.0-alpha.5` for `ensure_active_task`.
- **Middleware crate release intent** — Advance `aster_forge_middleware` from
  `0.1.0-alpha.6` to `0.1.0-alpha.7` for automatic rate-limit bucket cleanup
  and the scrape Basic auth feature; no other in-workspace crate depends on it
  at runtime.

### Fixed

- **`aster_forge_mail` requires a TLS backend** — building it with neither `rustls` nor
  `native-tls` now stops with a `compile_error!` naming both features instead of unresolved
  `lettre` imports. `aster_forge_db` drops the internal `mail-outbox-core` feature, which enabled
  the mail crate without a backend; `mail-outbox` and `mail-outbox-native-tls` select one. The
  full feature matrix runs every mail feature with each backend and checks the backend-less
  build fails on purpose (`scripts/test-mail-features.sh`, also in the per-crate job). (#163)
- **Stable Clippy with all features** — `assert_is_empty` in middleware,
  metrics and audit tests, the needless `async` on the OTLP exporter's
  `export` (now a ready future: the blocking send already runs on the
  periodic reader's thread). (#130)
- **Audit writer rejections carry no record (breaking)** — `AuditWriter::record`
  returns `AuditRecordError` (`Invalid(DbError)`, `NotRunning`, `Full`,
  `DirectFailed(WriteFailure<DbError>)`) instead of the generic
  `RecordError<AuditLogCreate, DbError>`, which handed the ~230-byte record back
  by value. No caller used the returned record, and logging the old error
  Debug-printed the whole request, details included. The rejected record is
  dropped; callers must not retry or write it another way (after
  `DirectFailed` the writer may still persist it). The error stays small
  (asserted), so stable Clippy's `result_large_err` no longer fires.
  `aster_forge_runtime::RecordError` is unchanged. (#130)
- **Master CI runs no longer cancel each other** — `cloud-files.yml` and
  `template.yml` keyed their concurrency group on the caller's workflow and
  ref, so a newer master push cancelled the previous push's Cloud Files job
  and failed its Required Rust CI gate. Push runs now key on the commit, like
  `rust.yml`. (#117)

- **Rate-limit memory growth (security)** — Keyed rate limiters no longer keep
  one bucket per key forever unless the product remembers to sweep them. The
  Actix `RateLimiterConfig`, the Axum `IpRateLimitConfig` and
  `KeyedRateLimitConfig`, and `NormalizedStringRateLimiter` now sweep expired
  buckets on the check path: the last sweep time lives in an atomic and, once
  the quota's replenish period (at least one second, `sweep_interval`) has
  passed, one caller wins a compare-exchange and runs `retain_recent`. No
  runtime or task is involved, live buckets keep their remaining quota, and
  rotating client IPs or usernames now hold at most a few periods' worth of
  keys. `retain_recent()` stays public for explicit control but products no
  longer need to call it. There is deliberately no hard key cap (governor's
  store has no cheap capacity API and the over-capacity policy is a product
  availability choice); the crate docs explain why. `IpRateLimitConfig`,
  `KeyedRateLimitConfig` and `NormalizedStringRateLimiter` gain a defaulted
  clock parameter and `with_clock` constructors for deterministic tests;
  existing `new(...)` and `from_fn_with_state(config, ip_rate_limit)` call
  sites compile unchanged.
  Downstream: AsterDrive can delete its manual WebDAV `retain_recent` sweep;
  AsterYggdrasil needs no wiring.

## [2026-11-23 batch] - 2026-11-23

Changes since `da09ee6b6ae57baba3a423438305e927ea51e475`. This batch selects
28 changed crates, including their affected internal consumers. Each advances
by one alpha version; the other seven crates retain their published versions.

### Added

- **Audit recovery files** — Preserve stopped writers' unconfirmed audit records in
  versioned private JSON for database reconciliation. Shutdown helpers retain the
  service failure and report incomplete drain even when preservation succeeds;
  records are never replayed automatically.
- **Reusable schema fixtures** — PostgreSQL/MySQL test containers reuse migrated
  template databases by schema fingerprint and producer version, with locked
  rebuilds, bounded connection probes and interrupted-build cleanup. Products retain
  migration, seed, naming and fingerprint ownership.

### Changed

- **TLS backend selection** — Keep rustls as the default for SMTP, Redis and
  SeaORM consumers while exposing explicit `native-tls` features alongside the
  existing HTTP, external-auth and OTLP choices. The workspace default graph
  now fails CI if `native-tls` is pulled in accidentally.
- **Metrics profile identity** — Use `astercosm-metrics/v1` as the shared
  schema token and document reverse-DNS product namespaces such as
  `com.astercosm.drive`; the product still supplies its own namespace through
  `with_profile`.
- **Configuration validation (breaking)** — Add an unconditional section-validation
  derive and a shared `load_config` pipeline. Forge-owned sections and product
  sections must implement `ValidatableConfig`; root configurations retain an
  explicit cross-section `validate` step.
- **Observability configuration (breaking)** — Provide reusable metrics identity,
  Prometheus/OTLP settings, bounded validation, and validated provider/recorder
  assembly for downstream products. `MetricsIdentity` implements `ValidatableConfig`;
  `MetricError::InvalidConfiguration(String)` retains field and constraint diagnostics
  across loader and direct-provider entrypoints and is no longer a Copy/unit variant.
- **Public API documentation** — Complete API rustdoc and enable the workspace
  `missing_docs` lint; clarify password verification timing contracts.

### Fixed

- **Panic filesystem side effects** — Linux private report writers require existing
  ancestor directories, so installing the default hook cannot create `data/`.
  Explicit bootstrap may create that directory before installing a new writer.
  Filesystem behavior is checked on Linux, macOS and Windows before release gates.

## [2026-11-21 batch] - 2026-11-21

The 31-crate release recorded by `da09ee6b6ae57baba3a423438305e927ea51e475`.

### Added

- **Release automation** — Detect manually versioned, unpublished crates and
  open a release PR containing format-preserving dependency pin updates and an
  explicit release plan. Validate committed lock contents, affected consumers,
  normalized archives and versioned development dependency ordering;
  archive verification compiles each normalized package without relying on
  unarchived sibling test fixtures. Dispatch publication through a crates.io-supported event only after both
  exact-merge CI workflows pass, repeating review and CI gates before requesting
  credentials. Interrupted publication
  can resume without re-uploading existing versions. Downstream package versions
  and security release scope remain maintainer-owned.

### Changed

- **Panic timestamp dependency** — Generate the default UTC millisecond panic
  timestamp with workspace-owned `time`; out-of-range system clocks report an
  unavailable marker without panicking inside the hook. Public APIs, task/runtime
  timestamps, database entities and encodings, WebDAV and the service template
  retain chrono. Track the broader migration in #75 and explicitly accept the
  unmaintained advisory RUSTSEC-2026-0543 until direct/upstream adoption is ready.
- **Dependency refresh** — Run `cargo upgrade --incompatible allow --pinned allow`
  and `cargo update`, including Actix Web 4.20, fuser 0.19, SQLx 0.9.1 and
  libsqlite3-sys 0.40. Linux FUSE accepts the new callback parameters and rejects
  ownership/privilege requests the fixed mount policy cannot represent.
  Remove unused dependency declarations and enable optional logging/HTTP
  dependencies only through their owning features.
- **Affected package versions** — Increment each of the 31 affected publishable
  crates by one alpha release and synchronize exact workspace dependency pins.
  Macros, API-doc macros and validation retain their versions. Versions record
  release intent; publication remains a separate reviewed step.
- **Daily security audit** — Run at 09:17 UTC every day instead of every Monday;
  manual dispatch remains available.

### Security

- **SMTP dependency fixes** — Require lettre >=0.11.24 to address
  RUSTSEC-2026-0560 through RUSTSEC-2026-0565 (STARTTLS response injection,
  dot-stuffing, whitespace EHLO panic, quoted-recipient routing, display-name
  panic and unbounded SMTP reply buffering). Add message/recipient, EHLO, bounded-response, STARTTLS-injection and
  bare-newline/chunk-boundary dot-stuffing regression tests.
- **Audit exceptions** — Remove the resolved libsqlite3-sys and crypto-bigint
  exceptions after dependency updates. Retain the scoped RSA, h2, paste and
  testcontainers tar exceptions with current dependency evidence, and record a
  scoped chrono maintenance exception linked to #75; this is accepted risk,
  not remediation.

### Fixed

- **Concurrent private lock creation on macOS** — Retry one transient ENOENT
  from descriptor-relative O_CREAT|O_NOFOLLOW before applying the same file
  identity/ownership checks, preventing false container-lock failures.

## [2026-11-17 batch] - 2026-11-17

Cumulative package changes since the first bulk release. This batch publishes
17 crate versions; the other 17 retain their already-published versions. Crates
continue to own their versions independently.

### Added

- **Bounded process execution** — Add `aster_forge_process` for direct child execution with bounded pipe capture, optional stdin/environment control, cancellation and deadlines, and owned Unix process-group / Windows Job Object cleanup. Product adapters retain retry, error-mapping, logging, and side-effect policy.

### Fixed

- **Process-tree completion** — Separate direct-child exit from tree cleanup, terminate descendants before waiting on inherited output pipes, and reap children before confirming Unix process groups or Windows Jobs are empty. Windows completion uses the Job's active-process count and closes setup handles on every exit path. Cleanup failures are explicit in `ProcessOutcome`.

### Changed

- **Published crate versions** — Publish `0.1.0-alpha.3` for auth, external-auth,
  middleware, observability, test-support, audit, database and metrics, and
  `0.1.0-alpha.2` for cache, config, events, tasks, utils, WebDAV, runtime, XML and
  mail. The eleven direct updates include JWT 12 error handling, Redis 1.8.2 /
  rand 0.10.4 / Actix Web 4.19 dependency requirements, and the PostgreSQL-only
  test-support cleanup gate. Runtime, XML, mail, metrics, database and audit are
  explicitly republished to align exact internal dependencies and avoid old/new
  utils resolution conflicts; their public APIs are unchanged. Other package
  versions stay unchanged. All 17 versions are available on crates.io.

- **Dependency refresh** — Upgrade compatible workspace dependencies and move the JWT backend to `jsonwebtoken` 12.0.0. The auth adapter now handles the upstream fallible signing-key constructors while preserving the existing token contract and backend isolation.

- **CI selection** — Validate changed crates and their transitive workspace dependents on pushes and PRs, with separate reusable workflows for panic, process, authentication, HTTP/crypto, XML fuzzing and native Cloud Files. Keep a stable aggregate check; run workspace coverage and the complete regression suite weekly or manually. Generated service checks use the current Forge checkout.

- **Workspace dependencies** — Centralize member dependency versions while preserving per-consumer features and default-feature boundaries. Upgrade Actix Web to 4.19.0 / Actix HTTP to 3.21.0 and refresh Rust 1.95-compatible locked dependencies.

- **Panic reporting (breaking)** — Separate sensitive reports from public human/silent/custom diagnostics; inject product report writers, JSON sinks and timestamp policy. Default timestamps are UTC RFC3339; failed writes never expose raw reports on stderr. Linux private files reject symlinks, unsafe permissions and hard links; other platforms, including macOS where ACLs are not validated, require a product writer. Installation now happens once without chaining prior hooks or replacing later host hooks. Public config literals/trait derives and the install return type change; callbacks must not panic or block.

- **HTTP and crypto features (breaking; ten affected crates advance to alpha.2)** — HTTP consumers explicitly select request encodings, streaming, blocking, HTTP/2, charset, system proxy and TLS backends. Rustls supports AWS-LC, ring or an application-installed provider; async/blocking TLS selection preserves certificate and hostname verification. Bounded reads no longer require streaming or futures executors. Crypto consumers select Argon2 password hashing, SHA-256, HMAC-SHA256 and the existing secret-envelope format independently. Update consumer features instead of relying on workspace unification; authentication and OTLP retain an explicit, replaceable rustls/AWS-LC default.

## [0.1.0-alpha.1] - 2026-11-11

### Added

- First crates.io alpha release of all 33 AsterForge workspace crates. Each crate owns its version independently; this release uses `0.1.0-alpha.1` throughout, explicit internal dependency versions, and package README metadata.

- Product-neutral `aster_forge_macros::wire_enum!` generates string protocol enums with exact known-value mapping, lossless unknown strings, Serde support, and compile-time rejection of duplicate wire values. Consumers retain protocol and execution policy.

- Correlated local task/transaction diagnostics with consumer instance, trigger, capacity, claim sequence and timing, task lease identity, real transaction caller, phase timing and safe outcomes. Spawned work preserves context; idle polling stays at TRACE and raw handler/callback errors are omitted.

- Framework-neutral typed REST envelopes in `aster_forge_api::response`, preserving omitted data, explicit null, empty-object responses and optional typed error diagnostics. Product-defined codes are checked against success/error state during construction and deserialization; OpenAPI supports multiple codes/DTOs and nested references.
- Complete Axum HTTP middleware adapters for CSRF, runtime CORS, trusted-proxy client IPs, and IP/keyed rate limits. Actix/Axum CORS supports typed policy-rejection response factories, preserving product responses and required Vary fields while removing stale CORS grants; default empty 403 responses and request/response error classifications remain unchanged. Framework-neutral CSRF and keyed rate limiting are available under `aster_forge_middleware::shared` without enabling Actix. Compilable Actix and Axum examples demonstrate product policy and error boundaries.

### Changed

- **Outbound HTTP transport (breaking)** — Centralize async and blocking reqwest construction in `aster_forge_http`, with redirect/retry rejection, explicit proxy/TLS/timeouts and request observation through response headers. External-auth runtime configs add an optional product-owned HTTP client; update config literals and inject product transport policy. OTLP and Mailpit use the same factory.

- **Task consumers (breaking)** — Separate continuously replenished, capacity-bounded durable consumers from singleton scheduling. Replace the claim-store API with one atomic quota/selection/fenced-claim transaction, remove `fast_continue`, and rename singleton `.worker()` to `.singleton_worker()`. Named lifecycle groups expose per-runner liveness/readiness. Claim, release and handler tasks progress independently, retain bounded polling backoff, and are aborted and joined after drain/cooperative cancellation deadlines; unknown claims and uncooperative work retain leases until expiry. Typed heartbeat cancellation and renewal deadlines wake pending I/O; execution retains heartbeat renewal through result/control I/O, acknowledges reclaimed canceled work without invoking handlers, and confirms the persisted success/token fence before reporting success. Products must implement `confirm_task_succeeded` and atomically fence retry/failure/release writes against persisted cancellation when migrating execution stores. Products own cancellation permissions, states, and committed-output checkpoints. Add bounded queue-age and lease-takeover metrics. Consumers now implement `wakeup()` with instance-owned broadcast `TaskWakeup` subscriptions instead of competing notification futures; enqueue/config changes reach every subscribed lane and remain pending through in-flight claims. Migrate stores, execution adapters, handlers, components and downstreams together.

- **Aster Metrics v1 (breaking)** — Adopt OTel HTTP/DB/process instruments, seconds-based cumulative CPU, native memory/pool snapshots, versioned resource identity with independent product-defined node mode (`aster.node.mode` / `aster_node_mode`) and process role, standard Prometheus translation and `target_info`. HTTP adapters observe response-body completion/cancellation, complete HEAD without false cancellation, omit unmatched routes, and retain integer status attributes in OTLP. Pool sampling requires an application-unique static identity; registration rejects both OTel and translated Prometheus name collisions. Shared extensions move to `aster.*`; update dashboards/rules with the application revision. No legacy series aliases or duplicate instrumentation.
- Authentication key-length failures now return `AuthError::KeyTooShort` instead of `InvalidPolicy` for HMAC construction and algorithm-specific issuance/verification. Products can use the public `JwtAlgorithm::minimum_key_bytes()` to validate configuration at startup; exhaustive error mappings must handle the new variant.
- Trusted-proxy middleware documentation and adapter tests now match the existing right-to-left `X-Forwarded-For` trust walk, stopping at the first untrusted hop rather than accepting a spoofable leftmost value.
- Upgrade system sampling to `sysinfo` 0.40, retaining Rust 1.95 as the minimum. Failed system initialization retries on the next sampling interval while uptime, allocator, and exporter diagnostics continue to update.
- Move the documentation site and Rust API reference to `https://forge.docs.astercosm.com/`; `https://forge.astercosm.com/` is the product landing page. Existing documentation paths are retained.

- Upgrade `parking_lot` to 0.13.0. It retains Rust 1.95 as its minimum and removes automatic eventual fairness; fair unlocking is now explicit through the fair-unlock APIs.
- The Actix service template uses the shared `{code,msg,data?,error?}` envelope for API 404 responses. HTTP status and health probe payloads stay product-owned; generated OpenAPI/SDK artifacts describe the new template contract. Its HTTP client preserves typed-envelope JSON and reports non-JSON HTTP failures with their original status.
- System configuration persistence now uses `upsert_prevalidated` on bindings, stores, and free functions to make caller validation explicit. Rename existing `upsert` calls accordingly; validate logical values before any secret encoding. `ConfigRegistry::validate_value` is now `validate_value_structure`, while `normalize_value` remains the full validation pipeline.
- Rate-limit retry delays round all fractional seconds upward. Missing direct peers share a localhost quota bucket and cannot establish trust for forwarded headers.
- Runtime CORS preserves all `Vary` values, merges names case-insensitively, and respects `Vary: *`.
- Axum security headers only fill missing values, preserving product policies such as `Referrer-Policy: no-referrer`. Both transports generate a fresh UUID v4 request ID regardless of inbound request headers.

### Fixed

- Failed configuration reloads and connection reconciliations retry with bounded backoff even when no new notification or reconnect occurs. Recovery work is coalesced, and shutdown cancels retry waits and active callbacks.

### Security

- Upgrade Actix Web to 4.18.2 and locked Actix HTTP to 3.20.3, closing the request decompression and chunked-trailer advisories. Refresh Rust 1.95-compatible dependencies and OIDC 4.1.0, update the service template, and remove its obsolete proc-macro-error2 exception; audit exceptions explicitly distinguish unresolved upstream cryptography/HTTP2 risks from the test-only tar maintenance warning.

- Mail outbox diagnostics escape recipient, template and failure text on every retry/permanent-failure and persistence-error path, including historical rows. Email validation rejects control characters before trimming.

- **Bounded XML and WebDAV (breaking)** — Add an independent active-namespace quota (128 by default), count namespace declarations in embedded-subtree limits, and avoid pairwise writer attribute checks. PROPFIND/version-tree selectors deduplicate expanded names and bound copied bytes; property composers now require explicit `DavPropertyMaterializationLimits`. PATCH enforces immutable/checked-in version rules and returns the automatic checkout/checkin action for product transactions.
- **Persistence and identity boundaries** — Reject unsafe blob shards and Windows drive-qualified object keys; fence macOS content reads to the engine scope. Audit records validate before admission and return `RecordError::Invalid` without blocking valid records. Configuration updates and default seeding reject collation aliases before modifying the conflicting row and preserve system visibility; database diagnostics redact credential-bearing URLs and overlapping raw/encoded userinfo. Migration helpers quote extension/index identifiers as data.
- **External auth provider destinations (breaking)** — Dedicated Google, GitHub and QQ drivers use official destinations unconditionally. Use generic OIDC/OAuth2 for custom issuers or compatible services. Provider-option diagnostics omit rejected documents; mail diagnostic fields escape control characters. Scope/domain deduplication, mail fallback parsing and saturated cache reservations avoid repeated full scans while preserving order, fallback and TTL semantics.
- **HTTP and local state boundaries** — Both HTTP transports combine repeated forwarding fields before trusted-proxy resolution; an active CORS policy disabling credentials removes inherited credential headers. Unix test state uses verified per-user directories, non-truncating no-follow locks and private atomic files. The Linux memory example uses the same state-file mechanics, replaces restored ledgers with private files before mounting, and bounds documents to 16 MiB with 1 MiB upload chunks; it remains a synthetic adapter.

[Unreleased]: https://github.com/AsterCommunity/AsterForge/compare/b0c0e306e5c8cd299c04da5ff0b946b6f019e06e...HEAD
[2026-11-23 batch]: https://github.com/AsterCommunity/AsterForge/compare/da09ee6b6ae57baba3a423438305e927ea51e475...b0c0e306e5c8cd299c04da5ff0b946b6f019e06e
[2026-11-21 batch]: https://github.com/AsterCommunity/AsterForge/compare/964540389db08b070b24bcfb24cd353576a07932...da09ee6b6ae57baba3a423438305e927ea51e475
[2026-11-17 batch]: https://github.com/AsterCommunity/AsterForge/compare/0030ea4083e8739b176ec0cc0edf2ee1fae5f920...964540389db08b070b24bcfb24cd353576a07932
[0.1.0-alpha.1]: https://github.com/AsterCommunity/AsterForge/commit/0030ea4083e8739b176ec0cc0edf2ee1fae5f920
