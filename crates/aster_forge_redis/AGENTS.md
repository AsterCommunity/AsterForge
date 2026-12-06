# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_redis`. See [`../../docs/src/content/docs/crates/aster_forge_redis.md`](../../docs/src/content/docs/crates/aster_forge_redis.md) for the contract.

## Ownership Boundaries

- This crate is the only place that chooses the Redis TLS backend (RFC 0003, #166): one of `rustls-aws-lc-rs` (default), `rustls-ring` or `native-tls`, never two (`compile_error!`), or none (a `rediss://` endpoint is then `RedisClientError::Tls(TlsNotCompiled)`). Each rustls feature enables the matching `aster_forge_tls` provider. Nothing installs a rustls provider: redis-rs relies on rustls's feature-derived process default (`tests/rediss_handshake.rs` proves it). Consumers depend on it with `default-features = false` and enable no TLS feature of `redis`; `scripts/ci/check-db-tls-selection.py` enforces both.
- It owns Redis client construction: endpoints (URL, or base URL plus raw credentials), the `ConnectionManager` with explicit timeouts and reconnect limits. Cache semantics, event transport and config sync stay in their crates.
- Errors and `Debug` never contain the URL or the credentials. A redis-rs error is always held as `RedisDriverError` (#307), whose `Display` and `Debug` print only the kind and the server's code word and which has no `source()`; `redis_error()` returns the raw error and is never logged. `RedisDriverError::is_unavailable` is Forge's one Redis unavailability check: cache, events and config call it and never keep their own copy or a raw `redis::RedisError` in a public error.
- It depends only on `aster_forge_tls` and `aster_forge_utils` (L0).

## Validation

```bash
cargo test -p aster_forge_redis
python3 scripts/ci/crate-test-plan.py --run aster_forge_redis   # every TLS mode, the compile error, the consumer scripts
python3 scripts/ci/check-db-tls-selection.py
```
