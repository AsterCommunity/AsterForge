//! The probe a `PostgreSQL` or `MySQL` pool runs before it hands out an idle connection (#467):
//! whether the server still accepts writes. It replaces sqlx's ping, at the same cost (one round
//! trip), and closes a connection to a server that refuses writes, so the pool opens a new one.
//!
//! After a failover that leaves the old primary running read-only, the pool's connections to it
//! stay alive and pass a ping, so every write on them would fail (`DatabaseErrorKind::ReadOnly`)
//! until the connection was replaced: up to sqlx's 30-minute `max_lifetime`. With the probe the
//! pool drops them at the next acquire, and a new connection resolves the host name again and
//! reaches the new primary. sqlx runs the probe only on idle connections it reuses, never on one
//! it has just opened: while no writable server exists, a write fails as `ReadOnly`, and the next
//! acquire tries again, with no reconnect loop.
//!
//! Every Forge pool is a writer pool and probes. A pool pointed at a read replica would close an
//! idle connection at each acquire and open a new one (churn, not failure); a product that adds a
//! replica pool gets an explicit access type then.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sea_orm::sqlx::{Executor as _, Row as _};
use sea_orm::{ConnectOptions, DatabaseBackend};

/// Whether the server refused writes at the last probe, for edge-triggered logging: the first
/// refusal is a WARN, the repeats DEBUG, the recovery an INFO.
#[derive(Debug, Default)]
pub(super) struct WritableEdge {
    refusing: AtomicBool,
}

impl WritableEdge {
    /// Records one probe and returns whether the pool may hand out the connection.
    pub(super) fn observe(&self, writable: bool, backend: &'static str) -> bool {
        if writable {
            if self.refusing.swap(false, Ordering::AcqRel) {
                aster_forge_logging::info!(
                    backend,
                    "database server accepts writes again; pooled connections are reused"
                );
            }
        } else if self.refusing.swap(true, Ordering::AcqRel) {
            aster_forge_logging::debug!(
                backend,
                "database server refuses writes; closing another pooled connection"
            );
        } else {
            aster_forge_logging::warn!(
                backend,
                "database server refuses writes; closing its pooled connections"
            );
        }
        writable
    }
}

/// `PostgreSQL`: `on` on a hot standby and under `default_transaction_read_only`. A setting
/// reloaded with `pg_reload_conf()` reaches an idle session only after its next statement, so the
/// first acquire after such a reload can pass and its write fail once.
#[cfg(feature = "postgres")]
const POSTGRES_PROBE: &str = "SELECT current_setting('transaction_read_only')";

/// `MySQL`: `read_only` (which `super_read_only` sets too) or `innodb_read_only`. An account with
/// `SUPER` or `CONNECTION_ADMIN` can still write under `read_only` alone; the probe treats the
/// server as read-only all the same.
#[cfg(feature = "mysql")]
const MYSQL_PROBE: &str = "SELECT CAST(@@global.read_only OR @@global.innodb_read_only AS SIGNED)";

/// Replaces the ping before each acquire with the write probe on a `PostgreSQL` or `MySQL` pool.
/// Other backends keep the ping. The probe is sent as plain text, without arguments, so sqlx runs
/// it as a simple query (one round trip) and never prepares it, whatever the URL's statement
/// cache says.
pub(super) fn probe_before_acquire(options: &mut ConnectOptions, backend: DatabaseBackend) {
    let edge = Arc::new(WritableEdge::default());
    match backend {
        #[cfg(feature = "postgres")]
        DatabaseBackend::Postgres => {
            options
                .test_before_acquire(false)
                .map_sqlx_postgres_before_acquire(move |connection, _meta| {
                    let edge = Arc::clone(&edge);
                    Box::pin(async move {
                        let row = (&mut *connection).fetch_one(POSTGRES_PROBE).await?;
                        let read_only: String = row.try_get(0)?;
                        Ok(edge.observe(read_only != "on", "postgres"))
                    })
                });
        }
        #[cfg(feature = "mysql")]
        DatabaseBackend::MySql => {
            options
                .test_before_acquire(false)
                .map_sqlx_mysql_before_acquire(move |connection, _meta| {
                    let edge = Arc::clone(&edge);
                    Box::pin(async move {
                        let row = (&mut *connection).fetch_one(MYSQL_PROBE).await?;
                        let read_only: i64 = row.try_get(0)?;
                        Ok(edge.observe(read_only == 0, "mysql"))
                    })
                });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
