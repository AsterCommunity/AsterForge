//! Process-lifetime "in use" locks on schema templates.
//!
//! A process that obtained a template keeps a server-side lock on it until the process exits:
//! `pg_advisory_lock_shared` on `PostgreSQL`, a process-unique `GET_LOCK` name on `MySQL`. The
//! locks live on dedicated connections owned by one background thread with its own runtime, so
//! they outlive the test runtime that took them, and the server releases them when the process
//! dies (its connections close). The stale-template sweep never drops a template with a live
//! lock, however old the template is.

use std::collections::HashMap;
use std::sync::{Mutex, mpsc};

use sea_orm::sqlx::{Connection, MySqlConnection, PgConnection};
use tokio::sync::oneshot;

/// A statement to run once on the dedicated connection for `url`, keeping its session open.
struct Hold {
    url: String,
    sql: String,
    done: oneshot::Sender<Result<(), String>>,
}

enum Session {
    Postgres(PgConnection),
    MySql(MySqlConnection),
}

/// Runs `sql` (which takes a session-level lock) on this process's dedicated connection to
/// `url`, and keeps that connection open until the process exits.
///
/// # Panics
///
/// Panics when the keeper thread cannot start, or the connection or statement fails.
pub(crate) async fn hold(url: &str, sql: String) {
    let (done, finished) = oneshot::channel();
    keeper()
        .send(Hold {
            url: url.to_owned(),
            sql,
            done,
        })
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
                    let mut sessions: HashMap<String, Session> = HashMap::new();
                    while let Ok(hold) = receiver.recv() {
                        let result = runtime.block_on(run(&mut sessions, &hold.url, &hold.sql));
                        let _ = hold.done.send(result);
                    }
                })
                .unwrap_or_else(|error| panic!("cannot start the template lock keeper: {error}"));
            sender
        })
        .clone()
}

async fn run(sessions: &mut HashMap<String, Session>, url: &str, sql: &str) -> Result<(), String> {
    if !sessions.contains_key(url) {
        let session = if url.starts_with("mysql:") {
            let mut connection = MySqlConnection::connect(url)
                .await
                .map_err(|error| error.to_string())?;
            // An idle session must not time out while the process still uses the template.
            sea_orm::sqlx::raw_sql("SET SESSION wait_timeout = 31536000")
                .execute(&mut connection)
                .await
                .map_err(|error| error.to_string())?;
            Session::MySql(connection)
        } else {
            Session::Postgres(
                PgConnection::connect(url)
                    .await
                    .map_err(|error| error.to_string())?,
            )
        };
        sessions.insert(url.to_owned(), session);
    }
    let result = match sessions.get_mut(url) {
        Some(Session::Postgres(connection)) => {
            sea_orm::sqlx::raw_sql(sea_orm::sqlx::AssertSqlSafe(sql.to_owned()))
                .execute(&mut *connection)
                .await
                .map(|_| ())
        }
        Some(Session::MySql(connection)) => {
            // `GET_LOCK` reports failure in its result (0, or NULL on an error), not as an error.
            let acquired: Option<i64> =
                sea_orm::sqlx::query_scalar(sea_orm::sqlx::AssertSqlSafe(sql.to_owned()))
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(|error| error.to_string())?;
            if acquired != Some(1) {
                return Err(format!("lock not acquired ({acquired:?}): {sql}"));
            }
            Ok(())
        }
        None => return Err("no session".to_owned()),
    };
    result.map_err(|error| error.to_string())
}
