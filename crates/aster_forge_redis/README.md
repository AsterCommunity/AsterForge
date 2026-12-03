# aster_forge_redis

Redis client construction for Aster services, and the one place that selects the Redis TLS
backend (`rustls` by default, or `native-tls`; never both). `aster_forge_cache`,
`aster_forge_events` and `aster_forge_config` connect through it and select no TLS themselves.

Guide: <https://forge.docs.astercosm.com/crates/aster_forge_redis/>
