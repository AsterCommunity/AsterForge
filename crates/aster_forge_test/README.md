# aster_forge_test

Shared integration-test infrastructure for Aster services.

This crate packages the container machinery that Aster products previously duplicated in
their `tests/common` modules: one shared reusable PostgreSQL, MySQL, and Redis container per
checkout (Mailpit is one per suite), health checks before reuse, label-scoped reclamation of
stale containers, a registry inside each database server of the databases Forge created, and
readiness wait helpers. Liveness of test processes rests on process leases (a locked file per
process), never on PIDs.

Everything here is test support code. Failures panic with descriptive messages instead of
returning recoverable errors, because a broken test environment should fail fast and loud.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.6`. Check crates.io for published availability.

```toml
[dev-dependencies]
aster_forge_test = "=0.1.0-alpha.6"
```

## Features

Default features: none.

Available features: `containers`, `logs`, `mysql`, `postgres`, `process`, `redis`, `smtp`. Select features according to the integration documentation.

## Docker requirements

Containers need a Docker daemon on the same machine as the tests: a Unix socket, a named pipe,
or a loopback `tcp`/`http`/`https` `DOCKER_HOST`. A remote daemon is refused at startup,
because ports are published on the daemon's `127.0.0.1` and probed on the test process's.

Docker Engine 28.0.0 or newer is the supported minimum. Older engines do not block other hosts
on the same layer-2 network from reaching ports published on `127.0.0.1`, and the Redis and
Mailpit test containers run without authentication. On an older engine, run the tests only on
a trusted network.

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_test)
- [Rust API reference](https://docs.rs/aster_forge_test/0.1.0-alpha.6)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
