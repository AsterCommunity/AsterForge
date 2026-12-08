# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_tasks`. See [`../../docs/src/content/docs/crates/aster_forge_tasks.md`](../../docs/src/content/docs/crates/aster_forge_tasks.md) for typed specs, lease and heartbeat, dispatch, runtime, scheduling, steps, and component contracts.

## Before Making Changes

1. Read `Cargo.toml`, `src/lib.rs`, the target module, and the crate documentation.
2. For persistence changes, also read `src/store/`, `src/migrations/` and the `ForgeStore` rules in `../aster_forge_db/AGENTS.md`; for lifecycle changes, read `aster_forge_runtime`.
3. Map `claim -> heartbeat/renew -> execute -> persist outcome -> release/retry`, marking every token fence, cancellation point, and crash point.

## Ownership Boundaries

- This crate owns typed task specs and registries, payload/result codecs, deduplication, steps, claim/heartbeat/lease mechanics, lane concurrency, dispatch and drain, periodic and scheduled runtimes, and component factories.
- Products own task kinds, business payload and result schemas, concrete processors, SeaORM entities and repositories, runtime configuration, metrics labels, audit, and administration APIs.
- This crate owns the `aster_forge_scheduled_tasks` table (RFC 0001): the crate-private entity and `ScheduledTaskDbStore` (the database `ScheduledTaskStore`) behind `store`, the frozen migration entries, their names (`src/migrations/names.rs`) and the legacy import behind `migrations`. A schema change is an entity change plus a new entry in `src/migrations/`, in the same change; released entries never change. Container tests run with `database-container-tests` and create tables only through `migrations()`. Neither feature selects a database TLS backend.

## Change Constraints

- Processing-token, owner, and claim-timestamp fences must cover heartbeat, success, retry, failure, and release. Once a worker loses its lease, it must not write final success.
- Calculate lane capacity before claiming. Do not overclaim and then hold leases behind a semaphore.
- Shutdown stops new claims, cancels or waits for workers, releases recoverable work into retry, and drains handles idempotently.
- Scheduled claims renew throughout execution. An ownership mismatch stops renewal without bluntly cancelling the business future; completion performs the final fence check.
- Retry, permanent, manual, timeout, and shutdown classifications come from explicit contracts, never error-string matching.
- Dedupe-key length, namespace, and wire stability are cross-process persistence contracts.
- Time comes from the product's `aster_forge_utils::time::Clock`, never the system clock (#273; the shared clippy contract disallows `Utc::now`, `Local::now` and `SystemTime::now`). Services take it at their boundary (`ClaimedTaskExecutionConfig.clock`, `PeriodicTask.clock`, `ScheduledPeriodicTask.clock`, `LeasedScheduledRuntimeConfig::new`, a trailing `clock: &dyn Clock` on `claim_due_for_lane`, `run_recorded_task_iteration` and the step helpers, `Arc<dyn Clock>` on the heartbeat loop). `ScheduledTaskDbStore` reads only its `StoreClock`, once per call, before its statement (`now_unlocked(WaitBound::RowLocksOf(..))`); `ScheduledTaskStore` requests carry no time except a completion's `finished_at`, the runner's measured body end (stored as `last_finished_at`); a completion's `updated_at` and `next_run_at` come from the store's reading (plus the completion's `interval`), never from the runner (#412). Tests use `ManualClock` and assert the times they pin.
- Store writes never read the row back after the write (#211): the first ensure of a catalog task is one `INSERT` (any insert error takes the existing-row refresh), and nothing after it touches the database.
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
