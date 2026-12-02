//! Process-lifetime "in use" locks on schema templates.
//!
//! A process that obtained a template keeps a server-side lock on it until the process exits:
//! `pg_advisory_lock_shared` on `PostgreSQL`, a process-unique `GET_LOCK` name on `MySQL` (the
//! names are frozen, see the `server` module). The locks live on dedicated connections owned by
//! one background thread with its own runtime, so they outlive the test runtime that took them,
//! and the server releases them when the process dies (its connections close). The stale-template
//! sweep never drops a template with a live lock, however old the template is.
//!
//! A cached session can die under the keeper (the server restarted, or the shared container was
//! replaced on the same port). Taking a lock then fails once; the keeper drops that session,
//! reconnects and retries, so later templates of the process keep working.

use std::collections::HashMap;
use std::sync::{Mutex, mpsc};

#[cfg(any(feature = "mysql-core", feature = "postgres-core"))]
use sea_orm::sqlx::Connection;
#[cfg(feature = "mysql-core")]
use sea_orm::sqlx::MySqlConnection;
#[cfg(feature = "postgres-core")]
use sea_orm::sqlx::PgConnection;
use tokio::sync::oneshot;

/// A template's in-use lock, as this process takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UseLock {
    /// `pg_advisory_lock_shared(key)` on the server of `url`.
    #[cfg(feature = "postgres-core")]
    Postgres { url: String, key: i64 },
    /// `GET_LOCK(name, 0)` on the server of `url`; `name` is unique to this process.
    #[cfg(feature = "mysql-core")]
    MySql { url: String, name: String },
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
    #[cfg(feature = "mysql-core")]
    MySql(MySqlConnection),
}

struct Hold {
    lock: UseLock,
    done: oneshot::Sender<Result<(), String>>,
}

/// Takes `lock` on this process's dedicated connection to its server and keeps that connection
/// open until the process exits.
///
/// # Panics
///
/// Panics when the keeper thread cannot start, or the lock cannot be taken even on a fresh
/// connection.
pub(crate) async fn hold(lock: UseLock) {
    let (done, finished) = oneshot::channel();
    keeper()
        .send(Hold { lock, done })
        .unwrap_or_else(|_| panic!("the template lock keeper thread stopped"));
    finished
        .await
        .unwrap_or_else(|_| panic!("the template lock keeper thread stopped"))
        .unwrap_or_else(|error| panic!("failed to hold a template lock: {error}"));
}

fn keeper() -> mpsc::Sender<Hold> {
    static KEEPER: Mutex<Option<mpsc::Sender<Hold>>> = Mutex::new(None);
    let mut keeper = KEEPER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    keeper
        .get_or_insert_with(|| {
            let (sender, receiver) = mpsc::channel::<Hold>();
            std::thread::Builder::new()
                .name("forge-test-template-locks".to_owned())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    let mut keeper = Keeper::default();
                    while let Ok(hold) = receiver.recv() {
                        let result = runtime.block_on(keeper.hold(hold.lock));
                        let _ = hold.done.send(result);
                    }
                })
                .unwrap_or_else(|error| panic!("cannot start the template lock keeper: {error}"));
            sender
        })
        .clone()
}

/// The keeper thread's state: one session per server, and every lock this process holds on it.
#[derive(Default)]
struct Keeper {
    sessions: HashMap<String, Session>,
    held: HashMap<String, Vec<UseLock>>,
}

impl Keeper {
    /// Takes `lock` on the server's session. When that fails, the session may be dead and every
    /// lock it held with it: the session is replaced, and all of this process's locks on that
    /// server are taken again on the new one before `lock`, so no template it still uses loses
    /// its protection.
    async fn hold(&mut self, lock: UseLock) -> Result<(), String> {
        let url = lock.url().to_owned();
        if let Err(first) = take(&mut self.sessions, &lock).await {
            self.sessions.remove(&url);
            for earlier in self.held.get(&url).into_iter().flatten() {
                take(&mut self.sessions, earlier).await.map_err(|error| {
                    format!("re-taking a held lock on a fresh connection: {error} (after: {first})")
                })?;
            }
            take(&mut self.sessions, &lock).await.map_err(|error| {
                format!("{error} (on a fresh connection; the first attempt: {first})")
            })?;
        }
        self.held.entry(url).or_default().push(lock);
        Ok(())
    }
}

async fn take(sessions: &mut HashMap<String, Session>, lock: &UseLock) -> Result<(), String> {
    if !sessions.contains_key(lock.url()) {
        let session = connect(lock).await?;
        sessions.insert(lock.url().to_owned(), session);
    }
    let session = sessions
        .get_mut(lock.url())
        .ok_or_else(|| "no keeper session".to_owned())?;
    match (session, lock) {
        #[cfg(feature = "postgres-core")]
        (Session::Postgres(connection), UseLock::Postgres { key, .. }) => {
            sea_orm::sqlx::query("SELECT pg_advisory_lock_shared($1)")
                .bind(*key)
                .execute(&mut *connection)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        #[cfg(feature = "mysql-core")]
        (Session::MySql(connection), UseLock::MySql { name, .. }) => {
            // `GET_LOCK` reports failure in its result (0, or NULL on an error), not as an error.
            let acquired: Option<i64> = sea_orm::sqlx::query_scalar("SELECT GET_LOCK(?, 0)")
                .bind(name.as_str())
                .fetch_one(&mut *connection)
                .await
                .map_err(|error| error.to_string())?;
            if acquired == Some(1) {
                Ok(())
            } else {
                Err(format!("GET_LOCK({name}) returned {acquired:?}"))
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
            Ok(Session::MySql(connection))
        }
    }
}
