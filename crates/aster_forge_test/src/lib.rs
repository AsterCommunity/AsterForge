//! Shared integration-test infrastructure for Aster services.
//!
//! Backing services (`PostgreSQL`, `MySQL`, Redis, Mailpit) run as shared, ownerless containers:
//! one per service configuration on a machine, health-checked before use, and created or replaced
//! (only when missing or deterministically broken) under a host-wide lock per container (see the
//! `docker` module, feature `containers`). Tests take isolated per-test resources from them:
//! databases and Redis namespaces owned by RAII guards; and immutable, fingerprint-addressed schema
//! templates built once under a database-server lock. Databases a crashed test leaves behind are
//! reclaimed by age; Redis keys it leaves behind are not, and are evicted by `allkeys-lru` under
//! memory pressure.
//!
//! Everything here is test support code. Failures panic with descriptive messages instead of
//! returning recoverable errors, because a broken test environment should fail fast and loud.

#[cfg(feature = "logs")]
pub mod logs;
pub mod temp;

#[cfg(feature = "containers")]
pub mod docker;
#[cfg(any(
    feature = "postgres-core",
    feature = "mysql-core",
    feature = "redis-core"
))]
pub mod resource;
#[cfg(feature = "containers")]
pub mod wait;

#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
mod database;
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
mod inuse;
#[cfg(feature = "containers")]
mod pause;
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
mod server;
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub mod template;

#[cfg(feature = "process")]
pub mod process;

#[cfg(feature = "smtp")]
pub mod smtp;

#[cfg(feature = "mysql-core")]
pub mod mysql;
#[cfg(feature = "postgres-core")]
pub mod postgres;
#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
pub mod redis;

#[cfg(feature = "containers")]
pub use docker::remove_test_containers;
#[cfg(feature = "mysql-core")]
pub use mysql::mysql;
#[cfg(feature = "postgres-core")]
pub use postgres::postgres;
#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
pub use redis::redis;
#[cfg(feature = "smtp")]
pub use smtp::mailpit;
#[cfg(any(feature = "postgres-core", feature = "mysql-core"))]
pub use template::TemplateSpec;
