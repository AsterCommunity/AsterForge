# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_redis`. See [`../../docs/src/content/docs/crates/aster_forge_redis.md`](../../docs/src/content/docs/crates/aster_forge_redis.md) for the contract.

## Ownership Boundaries

- This crate is the only place that selects the Redis TLS backend (RFC 0001, #166): `rustls` (default) or `native-tls`, never both (`compile_error!`), or neither (a `rediss://` endpoint is then `RedisClientError::TlsBackendNotCompiled`). Consumers depend on it with `default-features = false` and enable no TLS feature of `redis`; `scripts/ci/check-db-tls-selection.py` enforces both.
- It owns Redis client construction: endpoints (URL, or base URL plus raw credentials), the `ConnectionManager` with explicit timeouts and reconnect limits. Cache semantics, event transport and config sync stay in their crates.
- Errors and `Debug` never contain the URL or the credentials.
- It depends only on `aster_forge_utils` (L0).

## Validation

```bash
cargo test -p aster_forge_redis
python3 scripts/ci/crate-test-plan.py --run aster_forge_redis   # every TLS mode, the compile error, the consumer selection script
python3 scripts/ci/check-db-tls-selection.py
```
