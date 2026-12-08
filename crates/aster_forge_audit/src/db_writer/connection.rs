//! The writer's own database connection.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aster_forge_db::{DbError, DbHandles};
use sea_orm::DatabaseConnection;

/// How long [`WriterConnection::close`] waits for a server that does not answer.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// A connection the writer shares with no one, opened by the first write and replaced after an
/// attempt that was dropped or panicked; the store's where [`DbHandles::open_dedicated`] has none
/// to offer.
pub(super) struct WriterConnection {
    store: DatabaseConnection,
    handles: DbHandles,
    own: Mutex<Option<DatabaseConnection>>,
}

impl WriterConnection {
    pub(super) const fn new(store: DatabaseConnection, handles: DbHandles) -> Self {
        Self {
            store,
            handles,
            own: Mutex::new(None),
        }
    }

    fn own(&self) -> MutexGuard<'_, Option<DatabaseConnection>> {
        self.own.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The connection for one attempt; the writer runs one at a time.
    pub(super) async fn lease(&self) -> Result<Lease<'_>, DbError> {
        let own = self.own().clone();
        let database = match own {
            Some(database) => database,
            None => match self.handles.open_dedicated().await? {
                Some(database) => self.own().insert(database).clone(),
                None => self.store.clone(),
            },
        };
        Ok(Lease {
            connection: self,
            database,
            finished: false,
        })
    }

    /// Closes the writer's own connection once no attempt uses it any more.
    pub(super) async fn close(&self) {
        let own = self.own().take();
        if let Some(database) = own {
            // A server that does not answer ends the session itself.
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, database.close()).await;
        }
    }
}

/// One attempt's use of the connection. Dropped before [`Self::finish`], it gives the connection
/// up: the statement in flight still occupies it.
pub(super) struct Lease<'c> {
    connection: &'c WriterConnection,
    database: DatabaseConnection,
    finished: bool,
}

impl Lease<'_> {
    pub(super) const fn database(&self) -> &DatabaseConnection {
        &self.database
    }

    pub(super) fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if !self.finished {
            *self.connection.own() = None;
        }
    }
}
