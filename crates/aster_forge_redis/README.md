# aster_forge_redis

Redis client construction for Aster services, and the one place that chooses the Redis TLS
backend at compile time (`rustls-aws-lc-rs` by default, `rustls-ring` or `native-tls`; at most
one). `aster_forge_cache`, `aster_forge_events` and `aster_forge_config` connect through it and
choose no TLS themselves.

Guide: <https://forge.docs.astercosm.com/crates/aster_forge_redis/>
