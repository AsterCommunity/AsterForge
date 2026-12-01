//! Server-side registry of the databases Forge creates on a test server.
//!
//! Every database Forge creates has exactly one row in `resources` inside the server's own
//! `aster_forge_test_registry` database (a schema on `MySQL`). The row is the single source of
//! truth for that database:
//!
//! - `name` is the primary key, so inserting the row *reserves* the name: no two Forge callers
//!   can ever create, drop, or rebuild the same name at once, and a name with a row is never
//!   re-created by anyone else.
//! - `kind` and `suite` say who owns the database: a per-test database of one process, a
//!   suite-owned shared database, or a suite's schema template (`fixture` names it).
//! - `instance` is a fresh random id per create, so a handle never acts on a later database
//!   that reuses its name.
//! - `holder` is the lease token (see [`crate::lease`]) of the process currently responsible
//!   for the database: the owning process of a per-test database for its whole life, and the
//!   creating, building, or dropping process of any other kind while that operation runs. A
//!   settled shared database or template has no holder.
//!
//! Each step changes one row in one statement, so it is atomic on both backends without
//! transactions: `INSERT` reserves, `UPDATE ... WHERE holder IS NULL` (or `= <dead token>`)
//! claims, and `DELETE ... WHERE holder = <me>` releases. A database is dropped only by the
//! process that holds its row, and the row is deleted only after the drop. A process that dies
//! at any point leaves its rows held by a dead token; the next start of the server claims each
//! such row from the dead token, drops the database (`IF EXISTS`), and deletes the row.
//!
//! Because the registry lives inside the server, it is replaced together with the container: a
//! recreated server starts with an empty registry and no databases, and nothing on the host
//! can disagree with it.

use crate::database::{connect_with_retry, is_concurrent_create, is_unique_violation};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, Value};
use std::future::Future;
use std::time::Duration;

/// Database (schema) holding the registry on every test server; never usable by products.
pub(crate) const REGISTRY_DATABASE: &str = "aster_forge_test_registry";
/// How long a caller waits for another live process to finish building or creating a
/// database before giving up. Generous: a template build runs a product's full migrations.
const HOLDER_WAIT: Duration = Duration::from_mins(15);
const HOLDER_POLL: Duration = Duration::from_millis(100);

/// Who owns a registered database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A per-test database owned by the holding process.
    Process,
    /// A suite-owned database that outlives its creator.
    Shared,
    /// A suite fixture's schema template.
    Template,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Shared => "shared",
            Self::Template => "template",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "process" => Self::Process,
            "shared" => Self::Shared,
            "template" => Self::Template,
            other => panic!("unknown test database registry kind {other:?}"),
        }
    }
}

/// One registry row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) suite: String,
    /// `<suite>/<fixture>` of a template.
    pub(crate) fixture: Option<String>,
    /// Product fingerprint of a template's contents.
    pub(crate) fingerprint: Option<String>,
    /// Random id of this database instance.
    pub(crate) instance: String,
    pub(crate) holder: Option<String>,
}

impl Record {
    fn describe(&self) -> String {
        let holder = self.holder.as_deref().map_or_else(
            || "none".to_owned(),
            |holder| {
                let state = if crate::lease::is_alive(holder) {
                    "live"
                } else {
                    "gone"
                };
                format!("{holder} ({state})")
            },
        );
        format!(
            "{} database of suite {:?}{} (holder: {holder})",
            self.kind.as_str(),
            self.suite,
            self.fixture
                .as_deref()
                .map(|fixture| format!(", fixture {fixture:?}"))
                .unwrap_or_default()
        )
    }
}

/// Registry of one test server, plus the DDL Forge runs on it.
///
/// Holds URLs only: a connection is opened per operation, because handles commonly live in a
/// `static` shared by tests that each run their own Tokio runtime.
#[derive(Debug, Clone)]
pub(crate) struct Registry {
    backend: DbBackend,
    admin_url: String,
    table_url: String,
}

impl Registry {
    /// Opens the registry of the server at `admin_url`, creating it on first use.
    pub(crate) async fn open(backend: DbBackend, admin_url: String, table_url: String) -> Self {
        let registry = Self {
            backend,
            admin_url,
            table_url,
        };
        registry.create_schema().await;
        registry
    }

    fn service(&self) -> &'static str {
        match self.backend {
            DbBackend::MySql => "MySQL",
            _ => "PostgreSQL",
        }
    }

    async fn create_schema(&self) {
        let create_database = match self.backend {
            DbBackend::MySql => format!(
                "CREATE DATABASE IF NOT EXISTS {}",
                self.quote(REGISTRY_DATABASE)
            ),
            _ => format!("CREATE DATABASE {}", self.quote(REGISTRY_DATABASE)),
        };
        if !self.exists(REGISTRY_DATABASE).await
            && let Err(error) = self.admin(&create_database).await
            && !is_concurrent_create(&error)
        {
            panic!(
                "failed to create the {} test database registry: {error}",
                self.service()
            );
        }
        let create_table = match self.backend {
            DbBackend::MySql => {
                "CREATE TABLE IF NOT EXISTS resources (
                    name VARCHAR(64) COLLATE utf8mb4_bin PRIMARY KEY,
                    kind VARCHAR(16) NOT NULL,
                    suite VARCHAR(255) NOT NULL,
                    fixture VARCHAR(512) NULL,
                    fingerprint TEXT NULL,
                    instance VARCHAR(32) NOT NULL,
                    holder VARCHAR(32) NULL
                )"
            }
            _ => {
                "CREATE TABLE IF NOT EXISTS resources (
                    name TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    suite TEXT NOT NULL,
                    fixture TEXT NULL,
                    fingerprint TEXT NULL,
                    instance TEXT NOT NULL,
                    holder TEXT NULL
                )"
            }
        };
        let connection = self.connect_registry().await;
        if let Err(error) = connection.execute_unprepared(create_table).await
            && !is_concurrent_create(&error)
        {
            panic!(
                "failed to create the {} test database registry table: {error}",
                self.service()
            );
        }
        close(connection).await;
    }

    async fn connect_registry(&self) -> DatabaseConnection {
        connect_with_retry(&self.table_url, self.service()).await
    }

    fn quote(&self, identifier: &str) -> String {
        match self.backend {
            DbBackend::MySql => format!("`{}`", identifier.replace('`', "``")),
            _ => format!("\"{}\"", identifier.replace('"', "\"\"")),
        }
    }

    /// A statement written with `$n` placeholders, in ascending order, for either backend.
    fn statement(&self, sql: &str, values: Vec<Value>) -> Statement {
        let sql = match self.backend {
            DbBackend::MySql => {
                let mut converted = String::with_capacity(sql.len());
                let mut characters = sql.chars().peekable();
                while let Some(character) = characters.next() {
                    if character == '$' {
                        while characters.peek().is_some_and(char::is_ascii_digit) {
                            characters.next();
                        }
                        converted.push('?');
                    } else {
                        converted.push(character);
                    }
                }
                converted
            }
            _ => sql.to_owned(),
        };
        Statement::from_sql_and_values(self.backend, sql, values)
    }

    async fn execute(&self, sql: &str, values: Vec<Value>) -> u64 {
        let connection = self.connect_registry().await;
        let affected = connection
            .execute_raw(self.statement(sql, values))
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "{} test database registry update failed: {error}",
                    self.service()
                )
            })
            .rows_affected();
        close(connection).await;
        affected
    }

    async fn records(&self, sql: &str, values: Vec<Value>) -> Vec<Record> {
        let connection = self.connect_registry().await;
        let rows = connection
            .query_all_raw(self.statement(sql, values))
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "{} test database registry query failed: {error}",
                    self.service()
                )
            });
        close(connection).await;
        rows.into_iter()
            .map(|row| {
                let text = |column: &str| -> Option<String> {
                    row.try_get::<Option<String>>("", column)
                        .unwrap_or_else(|error| panic!("bad registry column {column}: {error}"))
                };
                Record {
                    name: text("name").expect("registry name is not null"),
                    kind: Kind::parse(&text("kind").expect("registry kind is not null")),
                    suite: text("suite").expect("registry suite is not null"),
                    fixture: text("fixture"),
                    fingerprint: text("fingerprint"),
                    instance: text("instance").expect("registry instance is not null"),
                    holder: text("holder"),
                }
            })
            .collect()
    }

    pub(crate) async fn get(&self, name: &str) -> Option<Record> {
        self.records(
            "SELECT name, kind, suite, fixture, fingerprint, instance, holder FROM resources WHERE name = $1",
            vec![name.into()],
        )
        .await
        .into_iter()
        .next()
    }

    /// Reserves `record.name`; on conflict returns the row that holds the name.
    async fn insert(&self, record: &Record) -> Result<(), Record> {
        loop {
            let connection = self.connect_registry().await;
            let inserted = connection
                .execute_raw(self.statement(
                    "INSERT INTO resources \
                     (name, kind, suite, fixture, fingerprint, instance, holder) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                    vec![
                        record.name.clone().into(),
                        record.kind.as_str().into(),
                        record.suite.clone().into(),
                        record.fixture.clone().into(),
                        record.fingerprint.clone().into(),
                        record.instance.clone().into(),
                        record.holder.clone().into(),
                    ],
                ))
                .await;
            close(connection).await;
            match inserted {
                Ok(_) => return Ok(()),
                Err(error) if is_unique_violation(&error) => {
                    // The existing row may have been deleted since; then try again.
                    if let Some(existing) = self.get(&record.name).await {
                        return Err(existing);
                    }
                }
                Err(error) => panic!(
                    "{} test database registry insert failed: {error}",
                    self.service()
                ),
            }
        }
    }

    /// Moves the holder of `name` from `from` to `to`; returns whether this call did it.
    async fn swap_holder(&self, name: &str, from: Option<&str>, to: Option<&str>) -> bool {
        let to: Value = to.map(str::to_owned).into();
        match from {
            None => {
                self.execute(
                    "UPDATE resources SET holder = $1 WHERE name = $2 AND holder IS NULL",
                    vec![to, name.into()],
                )
                .await
                    == 1
            }
            Some(from) => {
                self.execute(
                    "UPDATE resources SET holder = $1 WHERE name = $2 AND holder = $3",
                    vec![to, name.into(), from.into()],
                )
                .await
                    == 1
            }
        }
    }

    /// Deletes the row of `name` if `holder` holds it.
    async fn remove(&self, name: &str, holder: &str) {
        self.execute(
            "DELETE FROM resources WHERE name = $1 AND holder = $2",
            vec![name.into(), holder.into()],
        )
        .await;
    }

    pub(crate) async fn exists(&self, name: &str) -> bool {
        let sql = match self.backend {
            DbBackend::MySql => "SELECT 1 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = $1",
            _ => "SELECT 1 FROM pg_database WHERE datname = $1",
        };
        let admin = connect_with_retry(&self.admin_url, self.service()).await;
        let found = admin
            .query_one_raw(self.statement(sql, vec![name.into()]))
            .await
            .unwrap_or_else(|error| {
                panic!("could not check whether test database {name} exists: {error}")
            })
            .is_some();
        close(admin).await;
        found
    }

    async fn admin(&self, sql: &str) -> Result<(), DbErr> {
        let admin = connect_with_retry(&self.admin_url, self.service()).await;
        let result = admin.execute_unprepared(sql).await.map(drop);
        close(admin).await;
        result
    }

    async fn drop_database(&self, name: &str) {
        let sql = match self.backend {
            DbBackend::MySql => format!("DROP DATABASE IF EXISTS {}", self.quote(name)),
            _ => format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.quote(name)),
        };
        self.admin(&sql).await.unwrap_or_else(|error| {
            panic!(
                "failed to drop {} test database {name}: {error}",
                self.service()
            )
        });
    }

    /// Creates `name`, which this process reserved (it holds the row); `held` is the guard
    /// that undoes the reservation.
    ///
    /// A name that turns out to exist was created outside Forge after the existence check:
    /// it is not ours, so the guard only gives the name back instead of dropping it. Any other
    /// failure may have committed, so the guard drops what may exist.
    async fn create_database(&self, held: Held, name: &str, template: Option<&str>) -> Held {
        let sql = match template {
            Some(template) => format!(
                "CREATE DATABASE {} TEMPLATE {}",
                self.quote(name),
                self.quote(template)
            ),
            None => format!("CREATE DATABASE {}", self.quote(name)),
        };
        let deadline = tokio::time::Instant::now() + TEMPLATE_BUSY_WINDOW;
        loop {
            match self.admin(&sql).await {
                Ok(()) => return held,
                Err(error) if crate::database::is_concurrent_create(&error) => {
                    held.release_name_only();
                    panic!(
                        "{} test database {name} was created outside aster_forge_test while \
                         Forge held the name; it is left alone",
                        self.service()
                    );
                }
                // A clone needs its template free of other sessions; a product's probe of its
                // own template holds one only briefly. Never cancelled mid-statement.
                Err(error)
                    if template.is_some()
                        && crate::database::is_template_in_use(&error)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(HOLDER_POLL).await;
                }
                Err(error) => panic!(
                    "failed to create {} test database {name}: {error}",
                    self.service()
                ),
            }
        }
    }

    /// Creates `name` for `suite`, records it, and returns its instance id. A per-test
    /// database stays held by this process; a shared one is released once it exists.
    ///
    /// # Panics
    ///
    /// Panics when the name is registered already (it belongs to someone), exists without a
    /// registry row (it was not created through Forge), or cannot be created.
    pub(crate) async fn create(
        &self,
        name: &str,
        kind: Kind,
        suite: &str,
        template: Option<&str>,
    ) -> String {
        let me = crate::lease::token();
        if let Some(template) = template {
            self.wait_until_settled(template).await;
        }
        let record = Record {
            name: name.to_owned(),
            kind,
            suite: suite.to_owned(),
            fixture: None,
            fingerprint: None,
            instance: new_instance(),
            holder: Some(me.to_owned()),
        };
        if let Err(existing) = self.insert(&record).await {
            panic!(
                "{} test database name {name} is taken by a {}",
                self.service(),
                existing.describe()
            );
        }
        if self.exists(name).await {
            // Not created through Forge: leave it alone, and give the name back.
            self.remove(name, me).await;
            panic!(
                "{} test database {name} already exists without a registry record; it was not \
                 created through aster_forge_test, so it is neither reused nor dropped",
                self.service()
            );
        }
        let held = self
            .create_database(Held::new(self, name), name, template)
            .await;
        if kind != Kind::Process {
            self.swap_holder(name, Some(me), None).await;
        }
        held.disarm();
        record.instance
    }

    /// Drops the per-test database `instance` this process holds; a no-op once it is gone.
    pub(crate) async fn drop_held(&self, name: &str, instance: &str) {
        let me = crate::lease::token();
        if self.get(name).await.is_some_and(|record| {
            record.holder.as_deref() == Some(me) && record.instance == instance
        }) {
            self.drop_database(name).await;
            self.remove(name, me).await;
        }
    }

    /// Drops a shared database or template of `suite` by name; with `instance`, only that
    /// instance (a no-op when the name is gone or belongs to a later database).
    ///
    /// # Panics
    ///
    /// Panics when the name belongs to another suite, is a per-test database, is being created
    /// or built by a live process, or exists without a registry row.
    pub(crate) async fn drop_shared(&self, name: &str, suite: &str, instance: Option<&str>) {
        let me = crate::lease::token();
        loop {
            let record = self.get(name).await;
            if let Some(instance) = instance
                && record
                    .as_ref()
                    .is_none_or(|record| record.instance != instance)
            {
                return;
            }
            let Some(record) = record else {
                assert!(
                    !self.exists(name).await,
                    "{} test database {name} exists without a registry record; it was not \
                     created through aster_forge_test, so it is not dropped",
                    self.service()
                );
                return;
            };
            assert!(
                record.suite == suite && record.kind != Kind::Process,
                "{} test database {name} is a {}; suite {suite:?} may not drop it",
                self.service(),
                record.describe()
            );
            let claimed = match record.holder.as_deref() {
                None => self.swap_holder(name, None, Some(me)).await,
                Some(holder) if holder != me && !crate::lease::is_alive(holder) => {
                    self.swap_holder(name, Some(holder), Some(me)).await
                }
                Some(_) => panic!(
                    "{} test database {name} is being created or built right now: {}",
                    self.service(),
                    record.describe()
                ),
            };
            if claimed {
                self.drop_database(name).await;
                self.remove(name, me).await;
                return;
            }
        }
    }

    /// Drops every database whose holder is gone.
    pub(crate) async fn sweep(&self) {
        let me = crate::lease::token();
        let held = self
            .records(
                "SELECT name, kind, suite, fixture, fingerprint, instance, holder FROM resources \
                 WHERE holder IS NOT NULL",
                Vec::new(),
            )
            .await;
        for record in held {
            let Some(holder) = record.holder.as_deref() else {
                continue;
            };
            if holder == me || crate::lease::is_alive(holder) {
                continue;
            }
            if self.swap_holder(&record.name, Some(holder), Some(me)).await {
                tracing::info!(database = %record.name, holder, "dropping test database of a gone process");
                self.drop_database(&record.name).await;
                self.remove(&record.name, me).await;
            }
        }
    }

    /// Waits while a live process creates or builds `name`.
    async fn wait_until_settled(&self, name: &str) {
        let me = crate::lease::token();
        let deadline = tokio::time::Instant::now() + HOLDER_WAIT;
        while let Some(record) = self.get(name).await {
            match record.holder.as_deref() {
                Some(holder)
                    if record.kind != Kind::Process
                        && (holder == me || crate::lease::is_alive(holder)) =>
                {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "{} test database {name} was still being built after {}s",
                        self.service(),
                        HOLDER_WAIT.as_secs()
                    );
                    tokio::time::sleep(HOLDER_POLL).await;
                }
                _ => return,
            }
        }
    }

    /// Returns the template `name` of `suite`/`fixture` with contents `fingerprint`, building
    /// it with `build` when it is missing, stale, or was left half-built by a gone process.
    ///
    /// Concurrent callers for one template wait for the single builder. After the template is
    /// settled, the fixture's templates under other names (left by an earlier rename) are
    /// dropped.
    ///
    /// # Panics
    ///
    /// Panics when the name belongs to something else, exists without a registry row, or the
    /// build fails.
    pub(crate) async fn ensure_template<Build, BuildFut>(
        &self,
        (suite, fixture): (&str, &str),
        name: &str,
        fingerprint: &str,
        build: Build,
    ) where
        Build: FnOnce() -> BuildFut,
        BuildFut: Future<Output = ()>,
    {
        let owner = format!("{suite}/{fixture}");
        let me = crate::lease::token();
        let deadline = tokio::time::Instant::now() + HOLDER_WAIT;
        let mut build = Some(build);
        loop {
            let claimed = match self.get(name).await {
                None => {
                    let record = Record {
                        name: name.to_owned(),
                        kind: Kind::Template,
                        suite: suite.to_owned(),
                        fixture: Some(owner.clone()),
                        fingerprint: Some(fingerprint.to_owned()),
                        instance: new_instance(),
                        holder: Some(me.to_owned()),
                    };
                    if self.insert(&record).await.is_err() {
                        continue;
                    }
                    if self.exists(name).await {
                        self.remove(name, me).await;
                        panic!(
                            "{} test database {name} already exists without a registry record; \
                             fixture {owner:?} must use another name",
                            self.service()
                        );
                    }
                    true
                }
                Some(record) => {
                    assert!(
                        record.kind == Kind::Template
                            && record.fixture.as_deref() == Some(owner.as_str()),
                        "{} test database {name} is a {}; fixture {owner:?} must use another name",
                        self.service(),
                        record.describe()
                    );
                    match record.holder.as_deref() {
                        None if record.fingerprint.as_deref() == Some(fingerprint)
                            && self.exists(name).await =>
                        {
                            break;
                        }
                        None => self.claim_template(name, None, fingerprint).await,
                        Some(holder) if holder != me && !crate::lease::is_alive(holder) => {
                            self.claim_template(name, Some(holder), fingerprint).await
                        }
                        Some(_) => {
                            assert!(
                                tokio::time::Instant::now() < deadline,
                                "{} test template {name} was still being built after {}s",
                                self.service(),
                                HOLDER_WAIT.as_secs()
                            );
                            tokio::time::sleep(HOLDER_POLL).await;
                            false
                        }
                    }
                }
            };
            if claimed {
                let held = Held::new(self, name);
                self.drop_database(name).await;
                let held = self.create_database(held, name, None).await;
                (build
                    .take()
                    .expect("a template is built at most once per call"))()
                .await;
                self.swap_holder(name, Some(me), None).await;
                held.disarm();
                break;
            }
        }
        self.retire_renamed(&owner, name).await;
    }

    async fn claim_template(&self, name: &str, from: Option<&str>, fingerprint: &str) -> bool {
        let me = crate::lease::token();
        let affected = match from {
            None => {
                self.execute(
                    "UPDATE resources SET holder = $1, fingerprint = $2 \
                     WHERE name = $3 AND holder IS NULL",
                    vec![me.into(), fingerprint.into(), name.into()],
                )
                .await
            }
            Some(from) => {
                self.execute(
                    "UPDATE resources SET holder = $1, fingerprint = $2 \
                     WHERE name = $3 AND holder = $4",
                    vec![me.into(), fingerprint.into(), name.into(), from.into()],
                )
                .await
            }
        };
        affected == 1
    }

    /// Drops the templates `owner` left under other names (an earlier rename).
    async fn retire_renamed(&self, owner: &str, current: &str) {
        let me = crate::lease::token();
        let retired = self
            .records(
                "SELECT name, kind, suite, fixture, fingerprint, instance, holder FROM resources \
                 WHERE kind = $1 AND fixture = $2 AND name <> $3",
                vec![Kind::Template.as_str().into(), owner.into(), current.into()],
            )
            .await;
        for record in retired {
            let claimed = match record.holder.as_deref() {
                None => self.swap_holder(&record.name, None, Some(me)).await,
                Some(holder) if holder != me && !crate::lease::is_alive(holder) => {
                    self.swap_holder(&record.name, Some(holder), Some(me)).await
                }
                // Another live caller is building it (for example an older test binary).
                Some(_) => false,
            };
            if claimed {
                self.drop_database(&record.name).await;
                self.remove(&record.name, me).await;
            }
        }
    }
}

/// How long a clone retries while another session holds its template.
const TEMPLATE_BUSY_WINDOW: Duration = Duration::from_secs(30);

/// Undoes a create or build that did not finish: drops the database and deletes the row this
/// process holds. Runs from `Drop`, so a panicking build or a cancelled future never leaves a
/// row held by a live process (which nobody else may reclaim until that process exits).
struct Held {
    registry: Option<Registry>,
    name: String,
    /// Whether undoing also drops the database (not when it belongs to someone else).
    drop_database: bool,
}

impl Held {
    fn new(registry: &Registry, name: &str) -> Self {
        Self {
            registry: Some(registry.clone()),
            name: name.to_owned(),
            drop_database: true,
        }
    }

    fn disarm(mut self) {
        self.registry = None;
    }

    /// Undoes only the reservation, now, and leaves the database alone.
    fn release_name_only(mut self) {
        self.drop_database = false;
        drop(self);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(registry) = self.registry.take() else {
            return;
        };
        let name = std::mem::take(&mut self.name);
        let drop_database = self.drop_database;
        // The row stays held by this live process if this fails, and is reclaimed after it
        // exits.
        crate::wait::finish_from_drop(
            "undoing an unfinished test database create",
            crate::lifecycle::DROP_CLEANUP_TIMEOUT,
            async move {
                let me = crate::lease::token();
                if drop_database {
                    registry.drop_database(&name).await;
                }
                registry.remove(&name, me).await;
                Ok(())
            },
        );
    }
}

fn new_instance() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn close(connection: DatabaseConnection) {
    if let Err(error) = connection.close().await {
        tracing::debug!(%error, "failed to close a test database registry connection");
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Registry};
    use sea_orm::DbBackend;

    fn registry(backend: DbBackend) -> Registry {
        Registry {
            backend,
            admin_url: String::new(),
            table_url: String::new(),
        }
    }

    #[test]
    fn placeholders_follow_the_backend() {
        let sql = "UPDATE resources SET holder = $1 WHERE name = $2 AND holder = $3";
        assert_eq!(
            registry(DbBackend::Postgres).statement(sql, Vec::new()).sql,
            sql
        );
        assert_eq!(
            registry(DbBackend::MySql).statement(sql, Vec::new()).sql,
            "UPDATE resources SET holder = ? WHERE name = ? AND holder = ?"
        );
    }

    #[test]
    fn identifiers_are_quoted_per_backend() {
        assert_eq!(registry(DbBackend::Postgres).quote("a\"b"), "\"a\"\"b\"");
        assert_eq!(registry(DbBackend::MySql).quote("a`b"), "`a``b`");
    }

    #[test]
    fn kinds_round_trip() {
        for kind in [Kind::Process, Kind::Shared, Kind::Template] {
            assert_eq!(Kind::parse(kind.as_str()), kind);
        }
        assert!(std::panic::catch_unwind(|| Kind::parse("other")).is_err());
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn a_database_created_outside_forge_during_a_reserved_create_is_left_alone() {
        use super::{Held, Record};
        use futures::FutureExt;
        use sea_orm::ConnectionTrait;
        let suite = crate::suite::TestContainerSuite::new("forge-registry-race");
        let server = crate::postgres::PostgresTestContainer::start(&suite).await;
        let admin_url = server.admin_url().to_owned();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let registry = Registry::open(
            DbBackend::Postgres,
            admin_url.clone(),
            format!("{base}/{}", super::REGISTRY_DATABASE),
        )
        .await;
        let name = format!("race_{}", uuid::Uuid::new_v4().simple());
        // Forge reserved the name and checked it was absent ...
        registry
            .insert(&Record {
                name: name.clone(),
                kind: Kind::Process,
                suite: "forge-registry-race".to_owned(),
                fixture: None,
                fingerprint: None,
                instance: super::new_instance(),
                holder: Some(crate::lease::token().to_owned()),
            })
            .await
            .unwrap();
        // ... then someone outside Forge created it before Forge's CREATE ran.
        let admin = sea_orm::Database::connect(&admin_url).await.unwrap();
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
            .await
            .unwrap();

        let attempt = std::panic::AssertUnwindSafe(registry.create_database(
            Held::new(&registry, &name),
            &name,
            None,
        ))
        .catch_unwind()
        .await;
        assert!(attempt.is_err());
        assert!(
            registry.exists(&name).await,
            "the foreign database survives"
        );
        assert!(
            registry.get(&name).await.is_none(),
            "the name was given back"
        );
        admin
            .execute_unprepared(&format!("DROP DATABASE \"{name}\""))
            .await
            .unwrap();
        admin.close().await.unwrap();
    }
}
