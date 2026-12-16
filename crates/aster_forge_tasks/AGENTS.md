# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_tasks`. See [`../../docs/src/content/docs/crates/aster_forge_tasks.md`](../../docs/src/content/docs/crates/aster_forge_tasks.md) for typed specs, lease and heartbeat, dispatch, runtime, scheduling, steps, and component contracts.

## Before Making Changes

1. Read `Cargo.toml`, `src/lib.rs`, the target module, and the crate documentation.
2. For persistence changes, also read `src/scheduled/store.rs`, `src/queue/store.rs`, `src/migrations/` and the `ForgeStore` rules in `../aster_forge_db/AGENTS.md`; for lifecycle changes, read `aster_forge_runtime`.
3. Map `claim -> heartbeat/renew -> execute -> persist outcome -> release/retry`, marking every token fence, cancellation point, and crash point.

## Ownership Boundaries

- This crate owns typed task specs and registries, payload/result codecs, deduplication, steps, claim/heartbeat/lease mechanics, lane concurrency, dispatch and drain, periodic and scheduled runtimes, and component factories.
- Products own task kinds, business payload and result schemas, concrete processors, SeaORM entities and repositories, runtime configuration, metrics labels, audit, and administration APIs.
- This crate owns the task queue's tables `aster_forge_tasks` and `aster_forge_task_lanes` (#695): the crate-private entities, `TaskStore` behind `store` (one executor applies every lifecycle event through `TaskState::next` under the task's row lock and writes the run's columns in the same statement; only the lane's claim builds a `Claim`, after locking the lane row; claims and purges read candidates in keyset pages, never by id lists, and decode each row under its lock: correctness against rows written outside the store comes from the quarantine (`quarantined_at`, set by a claim or purge that cannot decode a row, cleared by the reconcile's recheck, an upkeep step of its own), not from any SQL condition; listings report undecodable rows), the entries in `src/migrations/queue/` and `legacy::import_tasks` behind `migrations`. Nothing but the executor writes a task's status, token or lease.
- This crate owns the `aster_forge_scheduled_tasks` and `aster_forge_scheduled_task_events` tables (RFC 0001): the crate-private entity and `ScheduledTaskDbStore` behind `store` (the `ScheduledTaskStore` trait is crate-private, for in-crate test doubles; products use the store's own methods, #640), the frozen migration entries, their names (`src/migrations/names.rs`) and the legacy import behind `migrations`. A schema change is an entity change plus a new entry in `src/migrations/`, in the same change; released entries never change. Container tests run with `database-container-tests` and create tables only through `migrations()`. Neither feature selects a database TLS backend.

## Change Constraints

- Processing-token, owner, and claim-timestamp fences must cover heartbeat, success, retry, failure, and release. Once a worker loses its lease, it must not write final success.
- Calculate lane capacity before claiming. Do not overclaim and then hold leases behind a semaphore.
- Shutdown stops new claims, cancels or waits for workers, releases recoverable work into retry, and drains handles idempotently.
- Scheduled claims renew throughout execution. An ownership mismatch stops renewal without bluntly cancelling the business future; completion performs the final fence check, under the row lock it takes.
- A scheduled task's run status is one explicit state machine (`ScheduledRunState::next`, #695 §10). Only `complete_scheduled_task` writes the status columns and the events, in one transaction that locks the task's row and checks the claim's fence on what it read; a fenced completion writes nothing. Bodies return `ScheduledRunOutcome`; a panic is `Failed { code: "panic" }` with Forge's own text, never the payload. Never add a product record hook or a per-run history row back.
- Every write of a scheduled task row goes through `scheduled::store::update_one` (one row by its full primary key, #543's one-row exemption: on the pool, or under the row lock a completion holds). Every one-row write of a queue task row goes through `queue::store::row::update_locked` / `delete_locked` (one row by its full primary key, under the row lock the caller's locking read took). Never add a bulk `update_many`/`delete_many` there; a write to several rows uses `aster_forge_db::lock::KeyOrdered`.
- The leased group has no type parameters: tasks are `ScheduledTask { name, display_name, interval, jitter_cap, run }` whose closures capture what they need, so a Forge domain can build its own upkeep task (#706). The interval is read after every run.
- Retry, permanent, manual, timeout, and shutdown classifications come from explicit contracts, never error-string matching.
- Dedupe-key length, namespace, and wire stability are cross-process persistence contracts.
- A store handles its own time (#404). `TaskStore` reads its `aster_forge_db::clock::Clock` after the row or lane lock it takes (D1), in a function given it as `&TxnClock` (`apply_row`, `fence_row`, `claim_in`; #852) and dates leases, retries and finishes from that reading; products pass durations (`LeaseTtl`, a retry delay), never a reading. Never add a `now` or a `*_at` parameter to a queue API. `ScheduledTaskDbStore` dates a completion itself: `next_run_at` = its reading (after the row lock) + the completion's `interval` (#418); only `finished_at`, the measured body end, and `started_at` (that end less the body's `Instant` duration) come from the runner. Forge reads time here only in the runtime runners, through the `aster_forge_db::clock::Clock` handle: `PeriodicTask.clock` (a body's start and finish), and for scheduled tasks the schedule store's own clock (`ScheduledTaskStore::clock()`), read once at the body's finish (`runtime::measured`, `now_unlocked(WaitBound::NoLock)`; an unreadable clock leaves the claim to expire). The step helpers are pure and take `at`. `ScheduledTaskDbStore` reads its clock once per call: before the statement for ensure, claim, renew and release (`now_unlocked(WaitBound::RowLocksOf(..))`), after the row lock for a completion (`now(&locked)`). Tests use `ManualClock` behind a `Clock` and assert the times they pin.
- Store writes never read the row back after the write (#211): an ensure reads the row first and inserts only a missing one (#449; any insert error takes the existing-row refresh), and nothing after the insert touches the database. No statement of an ordinary tick may fail: `PostgreSQL` logs each one. A claim is one `UPDATE ... RETURNING` (`MySQL`: a read, then the update when due). The runner ensures the row when it starts and after a declined claim, never on every tick (`schedule/claim.rs`).
- Runtime/task registries must keep enums, wire values, presentation codes, and actually scheduled definitions consistent in both directions.
- Consumer wakeups use per-runner subscriptions to `TaskWakeup`; enqueue notifications must reach every subscribed lane and survive in-flight claims. Never restore a shared competing `Notify::notify_one` adapter. Diagnostics preserve consumer/claim/task ancestry, use bounded safe fields, and keep idle polls at TRACE.
- With `runtime`, `runtime-component`, `store` and `migrations` disabled, the spec, retry, and step core remains lightweight (no SeaORM).

## Validation

```bash
cargo test -p aster_forge_tasks
cargo check -p aster_forge_tasks --no-default-features
cargo test -p aster_forge_tasks --all-features
cargo clippy -p aster_forge_tasks --all-targets --all-features -- -D warnings
```

Concurrency tests use barriers or rendezvous points and assert one winner, no update on token mismatch, heartbeat loss, lane limits, renew and complete fences, shutdown release, panic mapping, deduplication, and step-transition postconditions.
- Forge domains ship their upkeep as one `ScheduledTask` each, built with `UpkeepSettings::task` (#706): settings are `UpkeepInterval` and `RetentionDays` keys the product declares, read on every run; a retention that does not read keeps every row (never the default); every step runs and `UpkeepSteps` reports the first failure. A step that deletes goes through `UpkeepSteps::drain` (#820), never a loop of its own: it calls again while a call deletes anything (a short call is no sign of being caught up: held rows end a call short), within the run's time budget; a scheduled body stops at its runtime's cancellation, so keep each call one bounded unit of work. A domain's raw cleanup method stays crate-internal behind a trait exported only with `test-support`. Never add a product-side schedule for a Forge cleanup.
