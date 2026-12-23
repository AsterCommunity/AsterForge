# aster_forge_db

Shared database utilities for Aster services.

This crate contains framework-neutral `SeaORM` helpers: connection setup, retry policy, offset
pagination, full-text search query helpers, whitelisted sorting, transaction wrappers with
outcome-aware side effects and read snapshots, and backend-aware row locking.
Product migrations, entities, and repository-specific query logic intentionally remain outside
this crate.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

This checkout targets `0.1.0-alpha.6`. Check crates.io for published availability.

```toml
[dependencies]
aster_forge_db = "=0.1.0-alpha.6"
```

## Features

Default features: `rustls` (the database TLS backend). `rustls` and `native-tls` exclude each other: to select `native-tls`, or no TLS backend, set `default-features = false`.

Available features: `database-container-tests`, `native-tls`, `rustls`, `test-support`. Select features according to the integration documentation.

## Race tests with pause points

Mark the step a race depends on with `pause_point!`. Unless `test-support` is
enabled, which products do for tests only, it expands to a compile-time check
that the name is a string and leaves no runtime code:

```toml
[dev-dependencies]
aster_forge_db = { version = "=0.1.0-alpha.6", features = ["test-support"] }
```

`test-support` (and `database-container-tests`, which implies it) is test-only.
A release-profile build with it enabled fails, because a normal dependency that
enables it would ship the test hooks. Find the enabling edge with
`cargo tree -e features -i aster_forge_db`. For a release-profile test run
(`cargo test --release`, `cargo bench`), set
`ASTER_FORGE_ALLOW_TEST_SUPPORT_IN_RELEASE=1` on that command only.

```rust,ignore
async fn refresh(db: DatabaseConnection, snapshot: Arc<PolicySnapshot>, user: i64) -> Result<()> {
    let group = read_group(&db, user).await?;
    aster_forge_db::pause_point!("policy_snapshot.after_read");
    snapshot.set(user, group);
    Ok(())
}
```

A test then forces the order it wants to check:

```rust,ignore
use aster_forge_db::testing::interleave::Scenario;

let scenario = Scenario::new();
let after_read = scenario.arm("policy_snapshot.after_read")?;
let a = scenario.spawn("a", refresh(db.clone(), snapshot.clone(), user));
let a_paused = after_read.reached().await?; // A has read g1
change_group(&db, "g2").await;
after_read.pass(1); // B goes straight through
scenario.spawn("b", refresh(db.clone(), snapshot.clone(), user)).join().await??;
a_paused.release();
a.join().await??;
assert_eq!(snapshot.get(user), Some("g1")); // the stale overwrite, reproduced
```

Points pause only tasks spawned by the scenario that armed them. The test's
waits (`reached`, `join`) are bounded by a timeout whose error names the point
or task; a paused task waits for the test. `join` reports cancellation and
panics. The scenario composes with `testing::commit_failure::fail_commit`
(PostgreSQL only, #575).

## Documentation

- [Integration guide and ownership boundaries](https://forge.docs.astercosm.com/crates/aster_forge_db)
- [Rust API reference](https://docs.rs/aster_forge_db/0.1.0-alpha.6)

This is an alpha release; public APIs may change. Product business rules, authorization and user-facing error mapping remain in the consuming application.

## License

Licensed under MIT OR Apache-2.0.
