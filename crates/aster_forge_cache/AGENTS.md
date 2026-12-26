# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_cache`. See [`../../docs/src/content/docs/crates/aster_forge_cache.md`](../../docs/src/content/docs/crates/aster_forge_cache.md) for backend, TTL, fallback, and health contracts.

## Before Making Changes

- Read `Cargo.toml`, `src/lib.rs`, the relevant backend, `tests/cache.rs`, and any container tests involved in the change.
- Read `aster_forge_runtime` for runtime health changes and `aster_forge_test` for real-container fixture changes.

## Ownership Boundaries

- This crate owns the byte-oriented `CacheBackend`, JSON extensions, memory and Redis backends, fallback circuits, reservations, and the optional runtime health component.
- Products own key naming, invalidation timing, session/token/verification-code semantics, fallback business policy, and error or metrics presentation.
- Keep the trait object-safe. Do not add business generics or product entities to the core interface for one consumer's convenience.

## Change Constraints

- Memory and Redis must expose the same observable semantics for TTL, `take`, set-if-absent, and cache groups (`tests/group_contract` runs on both).
- Cache groups (#451): invalidation drops one generation and never visits entries; never add an operation that scans or iterates the keyspace. Generations and entry versions must never repeat (Redis: random 128 bits drawn in Rust, since Lua's `math.random` is deterministic; memory: a per-store counter), so a lost generation only costs misses. A fill is a compare-and-set on the generations and the entry version the lookup saw; keep it so, or the read-then-backfill race returns. The local fallback's groups are voided when the circuit closes, and Redis deletes that fail are kept and repeated before the instance reads groups from Redis again; their bound collapses into root groups, which are `&'static str`, so keep `CacheGroup::new` taking a static root. `GroupFill` is `Clone` (a clone is the same compare-and-set guard: only the first fill lands), and `delete_one_in_group` deletes one leaf (the default calls `delete_in_group` with that leaf). `cache_backend_forward!` is test support: a `CacheBackend` test double writes it inside its `#[async_trait::async_trait] impl` to forward every method, with `except` for the ones it overrides. The macro (and `src/__private.rs`, its expansion support) compiles only with `test-support` or the crate's own unit tests; production builds have no macro, and a production wrapper forwards by hand because the trait deliberately has no default implementations. A new trait method updates the macro in the same change (`src/backend/forward.rs`), and the macro emits desugared signatures because `async-trait` does not expand macros inside `impl` blocks.
- `Some(0)`, a zero default TTL, expired reservations, and concurrent winners are hard boundaries. Backend behavior changes require comparative tests.
- Byte-key pending deletes (`backend/redis/byte_deletes.rs`): `get_bytes`, `take_bytes`, `set_bytes_if_absent`, `delete` and `delete_many` attempt replay; `set_bytes` (non-zero TTL) and `increment` do not flush. One batch per instance skips records pinned by writers. Only writers for a key already in that batch wait for it, even after eviction. A rejected increment returns `None`, not a local increment; while a key is kept, `get_bytes`, `take_bytes` and `set_bytes_if_absent`'s existence decision use only the local shadow (a stale Redis value never answers `NotClaimed`), and a successful write cancels only deletes recorded before it began. An empty replay snapshot sends no `DEL`; evictions past the 1,024-key bound count one `CacheEvent::ByteDeletesEvicted` per evicted key.
- Only connectivity and transient availability failures enter fallback, as `aster_forge_redis::RedisDriverError::is_unavailable` decides (#307); don't add a classifier here. Command or data errors such as WRONGTYPE must not masquerade as Redis outages. `CacheError` and `GcraStartupError` keep Redis failures as a `RedisDriverError` source and never put Redis's text in `Display`.
- GCRA buckets are a separate namespace: never let a byte-API method reach them (Redis: the reserved non-UTF-8 key prefix; memory: `GcraStore`, never moka). Redis decides with `TIME` inside the script; the memory store reads the injected clock under its lock and never awaits or calls the metrics recorder while holding it. Keep every value below 2^53 so the Lua and Rust arithmetic stay identical (the differential test pins it). Only `RedisFailure::Unavailable` may reach the caller's `GcraFallback`; never add a default fallback, and report degradation through `CacheMetrics` at the point it happens. The injected `aster_forge_utils::time::TimeSource` is read under the store lock (exemption 3 of #404): it must return promptly and never call back into the cache. A backward clock step limits more; `retry_after` is clamped to one period in both the Rust step and the Lua (the differential test pins it). Cache construction knows nothing about GCRA: no GCRA parameter, no `INFO`. GCRA's startup checks (Redis 5.0, the `RedisEvictionPolicy` read from `INFO memory`, never `CONFIG GET`) live in `check_gcra_support`, run once by `GcraLimiter::new`; `gcra_acquire` takes the `&GcraReady` proof only `GcraLimiter::new` builds, so keep `GcraReady` without public constructors, `Clone` or `Copy`.
- Every runtime degradation is logged and counted (`CacheEvent`) where it happens: circuit opened (once per outage, from `Closed` only) and closed (once per recovery, including after the probing state), command errors, a start on the local fallback (Redis unreachable at startup), and GCRA events, including deferred and late-failed GCRA checks. A new degradation point gets a `CacheEvent` variant and an `aster_forge_metrics::CacheClientMetrics` mapping in the same change.
- Runtime health reports backend mechanics only. It does not decide product readiness policy.
- A Redis that does not answer at startup under `FallbackToMemory` still builds the `RedisCache`, with its circuit open (#614): never a `MemoryCache` in its place, which would never reconnect. GCRA's checks are then deferred (`backend/redis/gcra_checks.rs`): until they pass every acquisition takes its `GcraFallback`; they rerun when the circuit lets a probe through, at most once per cooldown after a failure; a late failure logs ERROR once per failing run, counts `GcraEvent::LateChecksFailed` and reports `CacheError::GcraChecksFailed` to the health check. A Redis that answers at startup keeps the fail-fast checks.

## Validation

```bash
cargo test -p aster_forge_cache
cargo check -p aster_forge_cache --no-default-features
cargo test -p aster_forge_cache --features test-support --test cache
cargo test -p aster_forge_cache --all-features
cargo clippy -p aster_forge_cache --all-targets --all-features -- -D warnings
```

Redis clients are built through `aster_forge_redis` (`default-features = false`); never enable a TLS feature of `redis` here. The only TLS choice this crate makes is its default `redis-rustls = ["aster_forge_redis?/rustls-aws-lc-rs"]` (#386); a product that turns the defaults off selects on `aster_forge_redis` (#166). Redis behavior changes must run `tests/redis_container.rs`. Concurrent set-if-absent tests need a rendezvous and one-winner postconditions; do not gamble correctness on sleeps and scheduler luck.
