# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_tasks`. See [`../../docs/src/content/docs/crates/aster_forge_tasks.md`](../../docs/src/content/docs/crates/aster_forge_tasks.md) for typed specs, lease and heartbeat, dispatch, runtime, scheduling, steps, and component contracts.

## Before Making Changes

1. Read `Cargo.toml`, `src/lib.rs`, the target module, and the crate documentation.
2. For persistence changes, also read `src/scheduled/store.rs`, `src/queue/store.rs`, `src/migrations/` and the `ForgeStore` rules in `../aster_forge_db/AGENTS.md`; for lifecycle changes, read `aster_forge_runtime`.
3. Map `claim -> heartbeat/renew -> execute -> persist outcome -> release/retry`, marking every token fence, cancellation point, and crash point.

## Ownership Boundaries

- This crate owns typed task specs and registries, payload/result codecs, deduplication, steps, claim/heartbeat/lease mechanics, lane concurrency, dispatch and drain, periodic and scheduled runtimes, and component factories.
- Products own task kinds, business payload and result schemas, concrete processors, SeaORM entities and repositories, runtime configuration, metrics labels, audit, and administration APIs.
- This crate owns the task queue's tables `aster_forge_tasks` and `aster_forge_task_lanes` (#695): the crate-private entities, `TaskStore` behind `store` (one executor applies every lifecycle event through `TaskState::next` under the task's row lock and writes the run's columns in the same statement; only the lane's claim builds a `Claim`, after locking the lane row; claims and purges read candidates in keyset pages, never by id lists, and decode each row under its lock: correctness against rows written outside the store comes from the quarantine (`quarantined_at`, set by a claim or purge that cannot decode a row, cleared by a purge's recheck), not from any SQL condition; listings report undecodable rows), the entries in `src/migrations/queue/` and `legacy::import_tasks` behind `migrations`. Nothing but the executor writes a task's status, token or lease.
- This crate owns the `aster_forge_scheduled_tasks` table (RFC 0001): the crate-private entity and `ScheduledTaskDbStore` behind `store` (the `ScheduledTaskStore` trait is crate-private, for in-crate test doubles; products use the store's own methods, #640), the frozen migration entries, their names (`src/migrations/names.rs`) and the legacy import behind `migrations`. A schema change is an entity change plus a new entry in `src/migrations/`, in the same change; released entries never change. Container tests run with `database-container-tests` and create tables only through `migrations()`. Neither feature selects a database TLS backend.

## Change Constraints

- Processing-token, owner, and claim-timestamp fences must cover heartbeat, success, retry, failure, and release. Once a worker loses its lease, it must not write final success.
- Calculate lane capacity before claiming. Do not overclaim and then hold leases behind a semaphore.
- Shutdown stops new claims, cancels or waits for workers, releases recoverable work into retry, and drains handles idempotently.
- Scheduled claims renew throughout execution. An ownership mismatch stops renewal without bluntly cancelling the business future; completion performs the final fence check.
- Retry, permanent, manual, timeout, and shutdown classifications come from explicit contracts, never error-string matching.
- Dedupe-key length, namespace, and wire stability are cross-process persistence contracts.
- A store handles its own time (#404). The traits products implement receive durations, never a reading: `TaskClaimRequest` carries a `LeaseTtl` (the store reads its `aster_forge_db::clock::Clock` after its quota lock and derives `stale_before` / `expires_at` from that reading), `TaskHeartbeatStore::touch_task_heartbeat` gets the lease and its `LeaseTtl`, `TaskRetryUpdate` a `retry_delay` (`retry_at(now)` with the store's reading), and `TaskPermanentFailure` no time; the store builds the failed steps itself with the same reading. Never add a `now`, a `*_at` or a re-timing method like the removed `TaskClaimRequest::at` back to them. `ScheduledTaskDbStore` dates a completion itself: `next_run_at` = its reading + the completion's `interval` (#418); only `finished_at`, the measured body end, comes from the runner. Forge reads time here only in the runtime runners, through the `aster_forge_db::clock::Clock` handle: `PeriodicTask.clock`, and for scheduled tasks the schedule store's own clock (`ScheduledTaskStore::clock()`), both `now_unlocked(WaitBound::NoLock)` measurements of a body's start and finish (`runtime::measured`; an unreadable clock skips the record). The step helpers are pure and take `at`. `ScheduledTaskDbStore` reads only its clock, once per call, before its statement (`now_unlocked(WaitBound::RowLocksOf(..))`). Tests use `ManualClock` behind a `Clock` and assert the times they pin.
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
