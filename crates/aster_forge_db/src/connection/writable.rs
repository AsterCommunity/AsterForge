//! The probe a `PostgreSQL` or `MySQL` pool runs before it hands out an idle connection (#467):
//! whether the server still accepts writes. It replaces sqlx's ping, at the same cost (one round
//! trip), and closes a connection to a server that refuses writes, at most one per
//! [`REPLACE_INTERVAL`], so the pool opens a new one.
//!
//! After a failover that leaves the old primary running read-only, the pool's connections to it
//! stay alive and pass a ping, so every write on them would fail (`DatabaseErrorKind::ReadOnly`)
//! until the connection was replaced: up to sqlx's 30-minute `max_lifetime`. With the probe the
//! pool replaces them, and each new connection resolves the host name again (sqlx connects by
//! name, `TcpStream::connect((host, port))`) and reaches the new primary: the first at once, then
//! one per interval, so a pool of `n` connections has moved within about `n` intervals. Between
//! replacements a refused connection is handed out all the same: reads work on it, and a write
//! fails as `ReadOnly`, as it did before. So while no writable server exists, nothing reconnects
//! more than once per interval, whatever the request rate; sqlx probes only idle connections it
//! reuses, never one it has just opened.
//!
//! Every Forge pool is a writer pool and probes. A pool pointed at a read replica would replace
//! one connection per interval (churn, not failure); a product that adds a replica pool gets an
//! explicit access type then.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use sea_orm::sqlx::{Executor as _, Row as _};
use sea_orm::{ConnectOptions, DatabaseBackend};

/// The least time between two connections a pool closes because their server refuses writes.
/// Short enough that the pool has moved to a new primary within a few seconds per connection;
/// long enough that a read-only window (a maintenance `super_read_only`, the seconds before a
/// promotion, a DNS TTL) costs the demoted server one new connection per pool every 2 seconds,
/// not one per request.
pub(super) const REPLACE_INTERVAL: Duration = Duration::from_secs(2);

/// The least time between two WARNs that the server refuses writes. A pool that reaches writable
/// and read-only servers at once (old and new connections during a failover, or round-robin DNS
/// that includes a replica) flips with every probe; it warns once a minute, and announces the
/// recovery only of a refusal it warned about.
pub(super) const WARN_INTERVAL: Duration = Duration::from_mins(1);

/// What the probes of one pool have seen.
#[derive(Debug, Default)]
struct EdgeState {
    /// The last probe found the server refusing writes.
    refusing: bool,
    /// When the pool last closed a connection because its server refused writes.
    last_replaced: Option<Instant>,
    /// When the last WARN was logged.
    last_warned: Option<Instant>,
    /// A WARN was logged whose recovery has not been announced yet.
    warned: bool,
}

/// What one probe leads to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Logged {
    Nothing,
    Warn,
    Info,
    Debug,
    Replace,
    Trace,
}

/// The pool's view of whether its server accepts writes: when to replace a connection, and
/// edge-triggered logging (the first refusal a WARN, at most one per [`WARN_INTERVAL`], its
/// recovery an INFO, the rest DEBUG or TRACE).
#[derive(Debug, Default)]
pub(super) struct WritableEdge {
    state: Mutex<EdgeState>,
}

/// What the write probe found: the server accepts writes, or it is read-only (a replica after a
/// failover, `default_transaction_read_only`, `super_read_only`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerWrites {
    Accepted,
    Refused,
}

impl WritableEdge {
    /// Records one probe at `now` and returns whether the pool may hand out the connection: always
    /// for a writable server; for a refusing one, unless the pool closed no connection for that
    /// reason within [`REPLACE_INTERVAL`] (then this one is closed). Every log line names the
    /// `backend` and the pool `role` (`writer` or `dedicated`), so two pools of one process are
    /// distinguishable.
    pub(super) fn observe(
        &self,
        writes: ServerWrites,
        backend: &'static str,
        role: &'static str,
        now: Instant,
    ) -> bool {
        let (keep, logged) = self.decide(writes, now);
        match logged {
            Logged::Nothing => {}
            Logged::Warn => aster_forge_logging::warn!(
                backend,
                role,
                "database server refuses writes; replacing its pooled connections"
            ),
            Logged::Info => aster_forge_logging::info!(
                backend,
                role,
                "database server accepts writes again; pooled connections are reused"
            ),
            Logged::Debug => aster_forge_logging::debug!(
                backend,
                role,
                "database server refuses writes again; replacing its pooled connections"
            ),
            Logged::Replace => aster_forge_logging::debug!(
                backend,
                role,
                "database server refuses writes; closing one pooled connection"
            ),
            Logged::Trace => aster_forge_logging::trace!(
                backend,
                role,
                "database server refuses writes; connection kept until the next replacement"
            ),
        }
        keep
    }

    fn decide(&self, writes: ServerWrites, now: Instant) -> (bool, Logged) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if writes == ServerWrites::Accepted {
            if !state.refusing {
                return (true, Logged::Nothing);
            }
            state.refusing = false;
            let logged = if state.warned {
                state.warned = false;
                Logged::Info
            } else {
                Logged::Debug
            };
            return (true, logged);
        }
        let edge = if state.refusing {
            None
        } else {
            state.refusing = true;
            let warn = state
                .last_warned
                .is_none_or(|at| now.saturating_duration_since(at) >= WARN_INTERVAL);
            if warn {
                state.last_warned = Some(now);
                state.warned = true;
            }
            Some(if warn { Logged::Warn } else { Logged::Debug })
        };
        let replace = state
            .last_replaced
            .is_none_or(|at| now.saturating_duration_since(at) >= REPLACE_INTERVAL);
        if replace {
            state.last_replaced = Some(now);
        }
        let logged = edge.unwrap_or(if replace {
            Logged::Replace
        } else {
            Logged::Trace
        });
        (!replace, logged)
    }
}

/// `PostgreSQL`: `on` on a hot standby and under `default_transaction_read_only`. A setting
/// reloaded with `pg_reload_conf()` already holds for the probe: a session applies a pending
/// reload after reading its next command and before running it (`PostgresMain`), and the probe
/// runs in a transaction of its own.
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
pub(super) fn probe_before_acquire(
    options: &mut ConnectOptions,
    backend: DatabaseBackend,
    role: &'static str,
) {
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
                        let writes = if read_only == "on" {
                            ServerWrites::Refused
                        } else {
                            ServerWrites::Accepted
                        };
                        Ok(edge.observe(writes, "postgres", role, Instant::now()))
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
                        let writes = if read_only == 0 {
                            ServerWrites::Accepted
                        } else {
                            ServerWrites::Refused
                        };
                        Ok(edge.observe(writes, "mysql", role, Instant::now()))
                    })
                });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
