//! Shared integration-test infrastructure for Aster services.
//!
//! This crate packages the container machinery that Aster products previously duplicated in
//! their `tests/common` modules: one shared reusable `PostgreSQL`, `MySQL`, and Redis container
//! per checkout (Mailpit is one per suite, because its clear and count APIs act on the whole
//! mailbox), health checks before reuse, label-scoped reclamation of stale containers, a
//! server-side registry of the databases Forge creates, and readiness wait helpers.
//!
//! Ownership rests on three pieces of state, each with one owner:
//!
//! - **Process leases** (host): every test process holds an exclusively locked lease file for
//!   its lifetime. A lease token is alive exactly while that lock is held, so liveness never
//!   depends on PIDs.
//! - **Container labels and slot state** (Docker and host): labels identify Forge's containers;
//!   a per-slot state file records the generation, last use, and the lease tokens of users.
//! - **The database registry** (inside each database server): one row per database Forge
//!   created, recording its owner and the lease token responsible for it.
//!
//! See `docs/crates/aster_forge_test.md` for the invariants and failure model.
//!
//! Everything here is test support code. Failures panic with descriptive messages instead of
//! returning recoverable errors, because a broken test environment should fail fast and loud.

#[cfg(feature = "logs")]
pub mod logs;
pub mod temp;

#[cfg(feature = "containers")]
pub mod fixture;
// Also built for the `containers` unit tests, which run on every platform in CI.
#[cfg(all(
    feature = "containers",
    any(
        test,
        feature = "redis",
        feature = "redis-native-tls",
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls",
        feature = "smtp"
    )
))]
mod lease;
#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls",
    feature = "smtp"
))]
mod lifecycle;
#[cfg(feature = "containers")]
pub mod suite;
#[cfg(feature = "containers")]
pub mod wait;

#[cfg(any(
    feature = "mysql",
    feature = "mysql-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls"
))]
mod database;
#[cfg(any(
    feature = "mysql",
    feature = "mysql-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls"
))]
mod registry;

#[cfg(feature = "process")]
pub mod process;

#[cfg(feature = "smtp")]
pub mod smtp;

#[cfg(any(feature = "mysql", feature = "mysql-native-tls"))]
pub mod mysql;
#[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
pub mod postgres;
#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
pub mod redis;
