# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_runtime`. Treat [`../../docs/src/content/docs/crates/aster_forge_runtime.md`](../../docs/src/content/docs/crates/aster_forge_runtime.md) as authoritative for the component graph, health, leases, startup and shutdown, and buffered writer.

## Before Making Changes

1. Read `Cargo.toml`, `src/lib.rs`, the target module, and the crate documentation.
2. For component changes, list every component, dependency, health check, startup phase, task, and shutdown phase. Confirm graph direction and actual stop order.
3. Inspect consumer factories in DB, cache, tasks, mail, audit, and related crates. Subsystems expose bundles or factories; they do not create their own root registry.

## Ownership Boundaries

- This crate owns `AsterRuntime`, component, bundle, and registry graphs, health aggregation, startup and shutdown coordination, signal handling, the runtime-lease supervisor, and the generic buffered batch writer.
- It owns the `aster_forge_runtime_leases` table (RFC 0001): the crate-private entity and `RuntimeLeaseDbStore` (including its fence check `check_fence_in`, which returns the fence's lock witness `Locked<'t, RuntimeLeaseFence>` for a guarded write's `clock.now(&fenced)` (#441), and `current_holder`) behind `store`, the frozen migration entries, their names (`src/lease/migrations/names.rs`) and the legacy import behind `migrations`. A schema change is an entity change plus a new entry in `src/lease/migrations/`, in the same change; released entries never change. Container tests run with `database-container-tests` and create tables only through `migrations()`.
- Feature `db` holds the `database` runtime component over `aster_forge_db` handles (#180). None of `store`, `migrations` or `db` selects a database TLS backend.
- Products own resource creation, `AppState`, business startup, concrete health checks, audit/mail/task/DB adapters, and user-facing health or API representations.
- Shape (RFC 0004): every public item has one path, at the crate root (`aster_forge_runtime::AsterRuntime`). Modules are private and grouped by domain: `lease/{supervisor, store, migrations}`, `health/{report, registry}`, `buffered`, `component`, `lifecycle`, `startup`, `shutdown`, `phase`. Never make a module `pub` or re-export a domain module.
- Without `store`, `migrations` and `db`, this crate defines lifecycle mechanics without depending on Actix, SeaORM, or product entities.

## Change Constraints

- Component names, dependencies, and phases are cross-crate public contracts. Detect duplicates, missing dependencies, and cycles rather than relying on registration order.
- Shutdown follows the dependency graph, not handwritten order. When a graph layer runs concurrently, report ordering and error aggregation must remain deterministic and diagnosable.
- Required startup failure stops later startup work. Optional failure continues but must appear in the report.
- Health checks need scope, requirement, timeout, and panic/error isolation. Details and metrics labels remain low-cardinality.
- Lease acquisition, renewal, loss, and cancellation require owner and fence semantics. `RuntimeLeaseAcquire::Acquired` carries the stored `RuntimeLeaseOwner` (lease id, typed `RuntimeId` owner, generation, expiry) whose `fence()` builds the fence (#988); a stored owner that is not a runtime id (only `legacy::import().run()` can copy one) is `RuntimeLeaseStoreError::StoredOwnerNotRuntimeId` from `current_holder`/`find` and `owner: None` in a standby, never hidden as "not held". Losing the lease stops the corresponding worker group. Retry every renewal `Err` (including clock errors) before the local deadline, without classifying retryability or extending the deadline (#899). Wait half the renewal interval, capped at one second. `Ok(FencedWrite::Fenced)` stops the workload immediately. Renewal failures are edge-triggered (first WARN, repeats DEBUG, recovery INFO). A start panic cancels the workload token before attempting a bounded release.
- The store reads its own clock (#286, #273); callers pass no time. `current_holder` reads `Clock::now_unlocked(WaitBound::NoLock)`; each lease write (`try_acquire`, `renew`, `release`) reads `now_unlocked(WaitBound::RowLocksOf(..))` once, before its first statement, and dates an expiry only with `runtime_lease_expires_at(now, ttl)`. A zero TTL stores `now` and is immediately takeoverable; the supervisor substitutes `DEFAULT_RUNTIME_LEASE_TTL`, and direct store callers pass positive TTLs. The supervisor reads no wall clock: its deadlines are `tokio::time::Instant`. Never add a time back to `RuntimeLeaseClaim`, `renew` or `release`.
- Store writes never read the row back after the write (#211): an acquisition reads the row first (a plain read, #449) and inserts only a missing one (only a duplicate key takes the takeover path), and nothing after the insert touches the database. A standby attempt stays that one read: an `INSERT` that finds the row fails (one ERROR line per attempt on `PostgreSQL`), and on `MySQL` it, or a conditional `UPDATE`, waits for a guarded transaction that holds the row. Timestamps are truncated to microseconds before they are written or compared, so all three backends agree.
- Buffered writers must not lose records, double-schedule flushes, or await while holding locks across batch, delay, overflow, and shutdown paths.
- The buffered writer holds a failed write and repeats it without end (#457); there is no manual resume, and none may come back. The only lane that stays blocked is an `UnknownCommit` of a `SinkReplay::NotIdempotent` sink, which must never be written again.
- Never set a record aside because its write failed: a batch write has no per-record error, so a failing record and a failing storage look the same (Kafka's KIP-298 dropped sink-side dead letters for this reason). This is the exception to "one bad input must not stop the others": validate records at admission and hold. A quarantine was designed and rejected for it.
- A failed batch is halved down to one record and grows back after stored batches; the rest of it stays due and takes no later admission. `*_may_have_committed` never claims less than an earlier attempt may have done. An attempt of an idempotent sink has a time limit, a panic outside the sink restarts the loop with both lanes held, and a drain makes every retry due at once and repeats it every 250 ms until its deadline: one failure never ends a drain that has time left.
- Holds log shapes only, outside the state lock: WARN once, ERROR after a minute (only once one record failed alone) and every five minutes, INFO on recovery; a failure while the batch limit recovers is DEBUG.
- Signal handlers, task cancellation, and resource shutdown must tolerate idempotent calls.

## Validation

```bash
cargo test -p aster_forge_runtime
cargo test -p aster_forge_runtime --all-features
cargo clippy -p aster_forge_runtime --all-targets --all-features -- -D warnings
```

Focus on graph cycles, missing dependencies, duplicates, topological shutdown, phase panics and errors, health timeouts and scopes, signal cancellation, lease loss and takeover, buffer overflow and flush, and composition of multiple subsystem bundles.
