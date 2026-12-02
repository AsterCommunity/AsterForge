//! Process-lifetime "in use" locks on schema templates.
//!
//! A process that obtained a template keeps a server-side lock on it until the process exits: a
//! shared advisory lock on `PostgreSQL`, a session-unique `GET_LOCK` name on `MySQL` (the lock
//! identities are frozen, see the `server` module). The stale-template sweep never drops a
//! template with a live lock, however old the template is.
//!
//! # Model
//!
//! - One keeper thread with its own runtime owns one session per database server (keyed by URL),
//!   so the locks outlive the test runtimes that took them, and the server releases them when the
//!   process dies (its connections close).
//! - Each request runs as its own task under a deadline ([`REQUEST_DEADLINE`]) that also covers
//!   the wait for the server's turn. Requests for different servers never wait for each other.
//! - Locks are taken with non-blocking statements (`pg_try_advisory_lock_shared`,
//!   `GET_LOCK(name, 0)`), retried between statements, so a contended lock never leaves a
//!   statement waiting on the session that holds the other locks.
//! - A session whose statement was cut off (a deadline, a heartbeat out of time) is marked
//!   interrupted and never used again; it is not closed either, since it may still hold locks.
//! - A session is replaced make-before-break: a fresh session takes every held lock (`MySQL`
//!   names end with a per-session id, so both sessions can hold them at once) before the old one
//!   is closed. Replacing a slow or interrupted session never leaves a template unprotected.
//! - A heartbeat checks each session every [`HEARTBEAT`] and replaces a dead or interrupted one.
//!
//! # Failure model
//!
//! Only a session the server lost (a server restart, a killed connection) leaves its templates
//! unprotected, until the next heartbeat or request has taken the locks again on a fresh session;
//! a sweep in that window can drop a template only if its name is also older than the
//! reclamation age. A server that stays unreachable leaves the locks off until it is back; the
//! next request reports the error.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(any(feature = "mysql-core", feature = "postgres-core"))]
use sea_orm::sqlx::Connection;
#[cfg(feature = "mysql-core")]
use sea_orm::sqlx::MySqlConnection;
#[cfg(feature = "postgres-core")]
use sea_orm::sqlx::PgConnection;
use tokio::sync::{mpsc, oneshot};

/// Upper bound on one request: the wait for the server's turn, connecting, and taking the lock
/// (on a fresh session, every held lock too).
pub(crate) const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
/// How often each session is checked.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Pause between attempts on a lock another session holds in a conflicting mode.
const RETRY: Duration = Duration::from_millis(100);

/// A template's in-use lock, as this process takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UseLock {
    /// A shared advisory lock on `key` (`pg_try_advisory_lock_shared`) on the server of `url`.
    #[cfg(feature = "postgres-core")]
    Postgres { url: String, key: i64 },
    /// `GET_LOCK(prefix + <session id>, 0)` on the server of `url`: `prefix` names the template
    /// (`ftu_<16 hex>_`), and each keeper session appends its own 12-hex id.
    #[cfg(feature = "mysql-core")]
    MySql { url: String, prefix: String },
}

impl UseLock {
    fn url(&self) -> &str {
        match self {
            #[cfg(feature = "postgres-core")]
            Self::Postgres { url, .. } => url,
            #[cfg(feature = "mysql-core")]
            Self::MySql { url, .. } => url,
        }
    }
}

enum Session {
    #[cfg(feature = "postgres-core")]
    Postgres(PgConnection),
    /// `id` (12 hex, unique per session) ends this session's lock names.
    #[cfg(feature = "mysql-core")]
    MySql {
        connection: MySqlConnection,
        id: String,
    },
}

/// Whether a session can take another statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Condition {
    /// Every statement sent on it finished.
    Clean,
    /// A statement on it was cut off: its protocol state is unknown, so it is never used again,
    /// only replaced (it may still hold locks until then).
    Interrupted,
}

/// A keeper session and its condition.
struct Keeper {
    session: Session,
    condition: Condition,
}

impl Keeper {
    async fn connect(lock: &UseLock) -> Result<Self, String> {
        Ok(Self {
            session: connect(lock).await?,
            condition: Condition::Clean,
        })
    }

    /// Takes `lock`, retrying while another session holds it in a conflicting mode. Cut off
    /// between statements, the session stays clean; cut off during one, it is interrupted.
    async fn acquire(&mut self, lock: &UseLock) -> Result<(), String> {
        loop {
            self.condition = Condition::Interrupted;
            let taken = try_take(&mut self.session, lock).await;
            self.condition = Condition::Clean;
            if taken? {
                return Ok(());
            }
            tokio::time::sleep(RETRY).await;
        }
    }

    async fn ping(&mut self) -> bool {
        self.condition = Condition::Interrupted;
        let alive = ping(&mut self.session).await;
        self.condition = Condition::Clean;
        alive
    }
}

/// One database server: its session, and every lock this process holds there.
#[derive(Default)]
struct Server {
    keeper: Option<Keeper>,
    held: Vec<UseLock>,
}

impl Server {
    /// Takes `lock` (and remembers it) on the current session, or on a fresh one that takes every
    /// held lock too.
    async fn hold(&mut self, lock: &UseLock) -> Result<(), String> {
        if let Some(keeper) = self.usable() {
            match keeper.acquire(lock).await {
                Ok(()) => {
                    self.remember(lock);
                    return Ok(());
                }
                Err(error) => {
                    tracing::debug!(%error, "template lock keeper session failed; replacing it");
                }
            }
        }
        self.replace(lock, Some(lock)).await?;
        self.remember(lock);
        Ok(())
    }

    /// The current session, unless it is missing or interrupted.
    fn usable(&mut self) -> Option<&mut Keeper> {
        self.keeper
            .as_mut()
            .filter(|keeper| keeper.condition == Condition::Clean)
    }

    /// Make before break: a fresh session (to the server of `server`) takes every held lock and
    /// `extra` before it replaces the current one, which may still hold them.
    async fn replace(&mut self, server: &UseLock, extra: Option<&UseLock>) -> Result<(), String> {
        let mut fresh = Keeper::connect(server).await?;
        for lock in self.held.iter().chain(extra) {
            fresh
                .acquire(lock)
                .await
                .map_err(|error| format!("taking a lock on a fresh session: {error}"))?;
        }
        self.keeper = Some(fresh);
        Ok(())
    }

    fn remember(&mut self, lock: &UseLock) {
        if !self.held.contains(lock) {
            self.held.push(lock.clone());
        }
    }

    /// Replaces the session when it is missing, interrupted, or does not answer.
    async fn heartbeat(&mut self) {
        let Some(first) = self.held.first().cloned() else {
            return;
        };
        let alive = match self.usable() {
            Some(keeper) => keeper.ping().await,
            None => false,
        };
        if !alive && let Err(error) = self.replace(&first, None).await {
            tracing::warn!(%error, "template lock keeper could not restore its session");
        }
    }
}

/// A request to the keeper.
struct Hold {
    lock: UseLock,
    deadline: Duration,
    done: oneshot::Sender<Result<(), String>>,
}

/// Takes `lock` on this process's dedicated session to its server and keeps it until the process
/// exits.
///
/// # Panics
///
/// Panics when the keeper thread cannot start, or the lock cannot be taken within
/// [`REQUEST_DEADLINE`], even on a fresh session.
pub(crate) async fn hold(lock: UseLock) {
    hold_within(lock, REQUEST_DEADLINE)
        .await
        .unwrap_or_else(|error| panic!("failed to hold a template lock: {error}"));
}

/// [`hold`] with an explicit deadline, returning the failure.
pub(crate) async fn hold_within(lock: UseLock, deadline: Duration) -> Result<(), String> {
    let (done, finished) = oneshot::channel();
    keeper()
        .send(Hold {
            lock,
            deadline,
            done,
        })
        .map_err(|_| "the template lock keeper thread stopped".to_owned())?;
    finished
        .await
        .map_err(|_| "the template lock keeper thread stopped".to_owned())?
}

type Servers = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<Server>>>>>;

fn keeper() -> mpsc::UnboundedSender<Hold> {
    static KEEPER: Mutex<Option<mpsc::UnboundedSender<Hold>>> = Mutex::new(None);
    let mut keeper = KEEPER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    keeper
        .get_or_insert_with(|| {
            let (sender, receiver) = mpsc::unbounded_channel::<Hold>();
            std::thread::Builder::new()
                .name("forge-test-template-locks".to_owned())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    runtime.block_on(serve(receiver));
                })
                .unwrap_or_else(|error| panic!("cannot start the template lock keeper: {error}"));
            sender
        })
        .clone()
}

/// The keeper loop: every request is its own task, so one slow server never delays another.
async fn serve(mut requests: mpsc::UnboundedReceiver<Hold>) {
    let servers: Servers = Arc::default();
    while let Some(request) = requests.recv().await {
        let server = server_for(&servers, request.lock.url());
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + request.deadline;
            // The wait for the server's turn counts against the deadline too. Running out of
            // time never closes a session: one cut off mid-statement is only marked interrupted.
            let result = match tokio::time::timeout_at(deadline, server.lock()).await {
                Ok(mut server) => tokio::time::timeout_at(deadline, server.hold(&request.lock))
                    .await
                    .ok(),
                Err(_) => None,
            }
            .unwrap_or_else(|| {
                Err(format!(
                    "no answer from {} within {:?}",
                    redact(request.lock.url()),
                    request.deadline
                ))
            });
            let _ = request.done.send(result);
        });
    }
}

/// The state of `url`'s server, created (with its heartbeat) on first use.
fn server_for(servers: &Servers, url: &str) -> Arc<tokio::sync::Mutex<Server>> {
    let mut servers = servers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(servers.entry(url.to_owned()).or_insert_with(|| {
        let server = Arc::new(tokio::sync::Mutex::new(Server::default()));
        let watched = Arc::downgrade(&server);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                let Some(server) = watched.upgrade() else {
                    return;
                };
                let deadline = tokio::time::Instant::now() + REQUEST_DEADLINE;
                if let Ok(mut server) = tokio::time::timeout_at(deadline, server.lock()).await {
                    let _ = tokio::time::timeout_at(deadline, server.heartbeat()).await;
                }
            }
        });
        server
    }))
}

/// A URL without its credentials, for messages.
fn redact(url: &str) -> String {
    match url.split_once("://").zip(url.rsplit_once('@')) {
        Some(((scheme, _), (_, host))) => format!("{scheme}://{host}"),
        None => url.to_owned(),
    }
}

/// One non-blocking attempt: `Ok(false)` when another session holds the lock in a conflicting
/// mode.
async fn try_take(session: &mut Session, lock: &UseLock) -> Result<bool, String> {
    match (session, lock) {
        #[cfg(feature = "postgres-core")]
        (Session::Postgres(connection), UseLock::Postgres { key, .. }) => {
            sea_orm::sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock_shared($1)")
                .bind(*key)
                .fetch_one(&mut *connection)
                .await
                .map_err(|error| error.to_string())
        }
        #[cfg(feature = "mysql-core")]
        (Session::MySql { connection, id }, UseLock::MySql { prefix, .. }) => {
            let name = format!("{prefix}{id}");
            // `GET_LOCK` reports failure in its result (0, or NULL on an error), not as an error.
            let acquired: Option<i64> = sea_orm::sqlx::query_scalar("SELECT GET_LOCK(?, 0)")
                .bind(name.as_str())
                .fetch_one(&mut *connection)
                .await
                .map_err(|error| error.to_string())?;
            match acquired {
                Some(1) => Ok(true),
                Some(_) => Ok(false),
                None => Err(format!("GET_LOCK({name}) returned NULL")),
            }
        }
        #[cfg(all(feature = "postgres-core", feature = "mysql-core"))]
        _ => Err(format!(
            "a keeper session of another backend serves {}",
            lock.url()
        )),
    }
}

async fn connect(lock: &UseLock) -> Result<Session, String> {
    match lock {
        #[cfg(feature = "postgres-core")]
        UseLock::Postgres { url, .. } => PgConnection::connect(url)
            .await
            .map(Session::Postgres)
            .map_err(|error| error.to_string()),
        #[cfg(feature = "mysql-core")]
        UseLock::MySql { url, .. } => {
            let mut connection = MySqlConnection::connect(url)
                .await
                .map_err(|error| error.to_string())?;
            // An idle session must not time out while the process still uses the template.
            sea_orm::sqlx::raw_sql("SET SESSION wait_timeout = 31536000")
                .execute(&mut connection)
                .await
                .map_err(|error| error.to_string())?;
            Ok(Session::MySql {
                connection,
                id: uuid::Uuid::new_v4().simple().to_string()[..12].to_owned(),
            })
        }
    }
}

/// Whether the session still answers.
async fn ping(session: &mut Session) -> bool {
    match session {
        #[cfg(feature = "postgres-core")]
        Session::Postgres(connection) => connection.ping().await.is_ok(),
        #[cfg(feature = "mysql-core")]
        Session::MySql { connection, .. } => connection.ping().await.is_ok(),
    }
}
