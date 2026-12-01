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
//! - `created` says whether Forge issued `CREATE DATABASE` for the row (set before the
//!   statement is sent). A row that only reserved the name never authorizes a `DROP`: whatever
//!   exists under it was not created by Forge.
//! - `created_at` orders the builds of one fixture: after a rename, only older templates of
//!   the fixture are retired, so two concurrent builds under different names never delete each
//!   other's template.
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
    /// Whether Forge issued `CREATE DATABASE` for this row.
    pub(crate) created: bool,
    /// When this instance was reserved, in nanoseconds since the Unix epoch.
    pub(crate) created_at: i64,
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
                    holder VARCHAR(32) NULL,
                    created BOOLEAN NOT NULL DEFAULT FALSE,
                    created_at BIGINT NOT NULL DEFAULT 0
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
                    holder TEXT NULL,
                    created BOOLEAN NOT NULL DEFAULT FALSE,
                    created_at BIGINT NOT NULL DEFAULT 0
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
                    created: row
                        .try_get::<bool>("", "created")
                        .unwrap_or_else(|error| panic!("bad registry column created: {error}")),
                    created_at: row
                        .try_get::<i64>("", "created_at")
                        .unwrap_or_else(|error| panic!("bad registry column created_at: {error}")),
                }
            })
            .collect()
    }

    pub(crate) async fn get(&self, name: &str) -> Option<Record> {
        self.records(
            "SELECT name, kind, suite, fixture, fingerprint, instance, holder, created, created_at FROM resources WHERE name = $1",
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
                     (name, kind, suite, fixture, fingerprint, instance, holder, created, created_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                    vec![
                        record.name.clone().into(),
                        record.kind.as_str().into(),
                        record.suite.clone().into(),
                        record.fixture.clone().into(),
                        record.fingerprint.clone().into(),
                        record.instance.clone().into(),
                        record.holder.clone().into(),
                        record.created.into(),
                        record.created_at.into(),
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

    /// Moves the holder of instance `instance` of `name` from `from` to `to`; returns whether
    /// this call did it. Pinning the instance means a row read earlier can only be claimed
    /// while it is still that database, never a later one that reuses the name.
    async fn swap_holder(
        &self,
        name: &str,
        instance: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> bool {
        let to: Value = to.map(str::to_owned).into();
        let affected = match from {
            None => {
                self.execute(
                    "UPDATE resources SET holder = $1 \
                     WHERE name = $2 AND instance = $3 AND holder IS NULL",
                    vec![to, name.into(), instance.into()],
                )
                .await
            }
            Some(from) => {
                self.execute(
                    "UPDATE resources SET holder = $1 \
                     WHERE name = $2 AND instance = $3 AND holder = $4",
                    vec![to, name.into(), instance.into(), from.into()],
                )
                .await
            }
        };
        affected == 1
    }

    /// Deletes the row of instance `instance` of `name` if this process holds it.
    async fn remove(&self, name: &str, instance: &str) {
        self.execute(
            "DELETE FROM resources WHERE name = $1 AND instance = $2 AND holder = $3",
            vec![name.into(), instance.into(), crate::lease::token().into()],
        )
        .await;
    }

    /// Records whether Forge issued `CREATE DATABASE` for the instance this process holds.
    async fn mark_created(&self, name: &str, instance: &str, created: bool) {
        self.execute(
            "UPDATE resources SET created = $1 WHERE name = $2 AND instance = $3 AND holder = $4",
            vec![
                created.into(),
                name.into(),
                instance.into(),
                crate::lease::token().into(),
            ],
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

    async fn drop_database(&self, name: &str) -> Result<(), String> {
        let sql = match self.backend {
            DbBackend::MySql => format!("DROP DATABASE IF EXISTS {}", self.quote(name)),
            _ => format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.quote(name)),
        };
        self.admin(&sql).await.map_err(|error| {
            format!(
                "failed to drop {} test database {name}: {error}",
                self.service()
            )
        })
    }

    /// Drops a database whose row this process claimed from `previous`, then deletes the row.
    ///
    /// If the drop fails, the claim goes back to `previous`, so the next caller (or the next
    /// sweep, for a gone holder) retries instead of finding a row held by a live process.
    ///
    /// A row that only reserved its name (Forge never issued `CREATE` for it) is deleted
    /// without a drop: whatever exists under the name was not created by Forge.
    async fn drop_claimed(&self, record: &Record, previous: Option<&str>) -> Result<(), String> {
        let me = crate::lease::token();
        if record.created
            && let Err(error) = self.drop_database(&record.name).await
        {
            self.swap_holder(&record.name, &record.instance, Some(me), previous)
                .await;
            return Err(error);
        }
        self.remove(&record.name, &record.instance).await;
        Ok(())
    }

    /// Creates `name` (optionally as a copy of `template`) for the instance this process holds.
    /// The row is marked as created before `CREATE` is sent, because a cancelled or failed
    /// statement may still commit.
    ///
    /// A name that turns out to exist was created outside Forge after the existence check, so
    /// it is not ours: the mark is taken back, so undoing only gives up the name, and this
    /// panics.
    async fn create_database(&self, instance: &str, name: &str, template: Option<&str>) {
        let sql = match template {
            Some(template) => format!(
                "CREATE DATABASE {} TEMPLATE {}",
                self.quote(name),
                self.quote(template)
            ),
            None => format!("CREATE DATABASE {}", self.quote(name)),
        };
        self.mark_created(name, instance, true).await;
        let deadline = tokio::time::Instant::now() + TEMPLATE_BUSY_WINDOW;
        loop {
            match self.admin(&sql).await {
                Ok(()) => return,
                Err(error) if crate::database::is_concurrent_create(&error) => {
                    self.mark_created(name, instance, false).await;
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
        let record = Record {
            name: name.to_owned(),
            kind,
            suite: suite.to_owned(),
            fixture: None,
            fingerprint: None,
            instance: new_instance(),
            holder: Some(me.to_owned()),
            created: false,
            created_at: now_nanos(),
        };
        loop {
            let snapshot = match template {
                Some(template) => Some(self.settled(template).await),
                None => None,
            };
            // Armed before the row is written, so a cancellation at any later await point
            // gives back exactly this reservation (and nothing else).
            let held = Held::new(self, name, &record.instance);
            if let Err(existing) = self.insert(&record).await {
                held.disarm();
                panic!(
                    "{} test database name {name} is taken by a {}",
                    self.service(),
                    existing.describe()
                );
            }
            assert!(
                !self.exists(name).await,
                "{} test database {name} already exists without a registry record; it was not \
                 created through aster_forge_test, so it is neither reused nor dropped",
                self.service()
            );
            self.create_database(&record.instance, name, template).await;
            // A template rebuilt or replaced while it was being copied may have produced a
            // mixed copy: discard it and copy again.
            if let (Some(template), Some(snapshot)) = (template, snapshot)
                && self.get(template).await.as_ref() != snapshot.as_ref()
            {
                drop(held);
                continue;
            }
            if kind != Kind::Process {
                self.swap_holder(name, &record.instance, Some(me), None)
                    .await;
            }
            held.disarm();
            return record.instance;
        }
    }

    /// Drops the per-test database `instance` this process holds; a no-op once it is gone.
    ///
    /// # Panics
    ///
    /// Panics when the drop fails; the row stays held, so calling again retries.
    pub(crate) async fn drop_held(&self, name: &str, instance: &str) {
        let me = crate::lease::token();
        if let Some(record) = self.get(name).await
            && record.instance == instance
            && record.holder.as_deref() == Some(me)
        {
            if record.created {
                self.drop_database(name)
                    .await
                    .unwrap_or_else(|error| panic!("{error}"));
            }
            self.remove(name, instance).await;
        }
    }

    /// Drops a shared database or template of `suite` by name; with `instance`, only that
    /// instance (a no-op when the name is gone or belongs to a later database).
    ///
    /// # Panics
    ///
    /// Panics when the name belongs to another suite, is a per-test database, is being created
    /// or built by a live process, exists without a registry row, or the drop fails.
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
            let previous = match record.holder.as_deref() {
                None => None,
                // A handle retrying its own drop after a cancellation: its claim still stands.
                // (The handle serializes its cleanups, so nothing else of it runs meanwhile.)
                Some(holder) if holder == me && instance == Some(record.instance.as_str()) => {
                    self.drop_claimed(&record, None)
                        .await
                        .unwrap_or_else(|error| panic!("{error}"));
                    return;
                }
                Some(holder) if holder != me && !crate::lease::is_alive(holder) => Some(holder),
                Some(_) => panic!(
                    "{} test database {name} is being created, built, or dropped right now: {}",
                    self.service(),
                    record.describe()
                ),
            };
            if self
                .swap_holder(name, &record.instance, previous, Some(me))
                .await
            {
                self.drop_claimed(&record, previous)
                    .await
                    .unwrap_or_else(|error| panic!("{error}"));
                return;
            }
        }
    }

    /// Drops every database whose holder is gone. Best effort: a failed drop is logged and its
    /// row handed back to the gone holder, so the next start retries.
    pub(crate) async fn sweep(&self) {
        let me = crate::lease::token();
        let held = self
            .records(
                "SELECT name, kind, suite, fixture, fingerprint, instance, holder, created, created_at FROM resources \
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
            if self
                .swap_holder(&record.name, &record.instance, Some(holder), Some(me))
                .await
            {
                tracing::info!(database = %record.name, holder, "dropping test database of a gone process");
                if let Err(error) = self.drop_claimed(&record, Some(holder)).await {
                    tracing::warn!(%error, "failed to drop a test database of a gone process");
                }
            }
        }
    }

    /// Waits while a live process creates or builds `name`; returns its settled row.
    async fn settled(&self, name: &str) -> Option<Record> {
        let me = crate::lease::token();
        let deadline = tokio::time::Instant::now() + HOLDER_WAIT;
        loop {
            let record = self.get(name).await;
            match record.as_ref().and_then(|record| record.holder.as_deref()) {
                Some(holder)
                    if record
                        .as_ref()
                        .is_some_and(|record| record.kind != Kind::Process)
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
                Some(holder)
                    if record
                        .as_ref()
                        .is_some_and(|record| record.kind == Kind::Template) =>
                {
                    panic!(
                        "{} test template {name} was left half-built by a gone process \
                         ({holder}); build it with ensure_schema_template before copying it",
                        self.service()
                    );
                }
                _ => return record,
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
        loop {
            let instance = new_instance();
            // Armed before any write, pinned to the instance this call would own.
            let held = Held::new(self, name, &instance);
            match self.get(name).await {
                None => {
                    let record = Record {
                        name: name.to_owned(),
                        kind: Kind::Template,
                        suite: suite.to_owned(),
                        fixture: Some(owner.clone()),
                        fingerprint: Some(fingerprint.to_owned()),
                        instance: instance.clone(),
                        holder: Some(me.to_owned()),
                        created: false,
                        created_at: now_nanos(),
                    };
                    if self.insert(&record).await.is_err() {
                        held.disarm();
                        continue;
                    }
                    assert!(
                        !self.exists(name).await,
                        "{} test database {name} already exists without a registry record; \
                         fixture {owner:?} must use another name",
                        self.service()
                    );
                }
                Some(record) => {
                    assert!(
                        record.kind == Kind::Template
                            && record.fixture.as_deref() == Some(owner.as_str()),
                        "{} test database {name} is a {}; fixture {owner:?} must use another name",
                        self.service(),
                        record.describe()
                    );
                    let previous = match record.holder.as_deref() {
                        None if record.fingerprint.as_deref() == Some(fingerprint)
                            && self.exists(name).await =>
                        {
                            held.disarm();
                            break;
                        }
                        None => None,
                        Some(holder) if holder != me && !crate::lease::is_alive(holder) => {
                            Some(holder)
                        }
                        Some(_) => {
                            held.disarm();
                            assert!(
                                tokio::time::Instant::now() < deadline,
                                "{} test template {name} was still being built after {}s",
                                self.service(),
                                HOLDER_WAIT.as_secs()
                            );
                            tokio::time::sleep(HOLDER_POLL).await;
                            continue;
                        }
                    };
                    // Claim exactly the row validated above, under a fresh instance id, so a
                    // clone that overlapped the rebuild can tell its copy is stale.
                    if !self
                        .claim_template(&record, previous, fingerprint, &instance)
                        .await
                    {
                        held.disarm();
                        continue;
                    }
                    // A takeover replaces what the previous instance created under the name; a
                    // row that only reserved the name proves nothing about what exists there.
                    if record.created {
                        self.drop_database(name)
                            .await
                            .unwrap_or_else(|error| panic!("{error}"));
                    }
                }
            }
            self.create_database(&instance, name, None).await;
            build().await;
            self.swap_holder(name, &instance, Some(me), None).await;
            held.disarm();
            break;
        }
        self.retire_renamed((suite, &owner), name).await;
    }

    async fn claim_template(
        &self,
        record: &Record,
        from: Option<&str>,
        fingerprint: &str,
        instance: &str,
    ) -> bool {
        let me = crate::lease::token();
        let affected = match from {
            None => {
                self.execute(
                    "UPDATE resources SET holder = $1, fingerprint = $2, instance = $3, \
                     created_at = $6 WHERE name = $4 AND instance = $5 AND holder IS NULL",
                    vec![
                        me.into(),
                        fingerprint.into(),
                        instance.into(),
                        record.name.clone().into(),
                        record.instance.clone().into(),
                        now_nanos().into(),
                    ],
                )
                .await
            }
            Some(from) => {
                self.execute(
                    "UPDATE resources SET holder = $1, fingerprint = $2, instance = $3, \
                     created_at = $7 WHERE name = $4 AND instance = $5 AND holder = $6",
                    vec![
                        me.into(),
                        fingerprint.into(),
                        instance.into(),
                        record.name.clone().into(),
                        record.instance.clone().into(),
                        from.into(),
                        now_nanos().into(),
                    ],
                )
                .await
            }
        };
        affected == 1
    }

    /// Drops the older templates `owner` left under other names (an earlier rename).
    ///
    /// Only templates reserved before the current one are retired: two builds of one fixture
    /// under different names (for example two product versions running at once) never delete
    /// each other's template; the newest one wins.
    async fn retire_renamed(&self, (suite, owner): (&str, &str), current: &str) {
        let me = crate::lease::token();
        let Some(current) = self.get(current).await else {
            return;
        };
        let retired = self
            .records(
                "SELECT name, kind, suite, fixture, fingerprint, instance, holder, created, \
                 created_at FROM resources WHERE kind = $1 AND fixture = $2 AND name <> $3",
                vec![
                    Kind::Template.as_str().into(),
                    owner.into(),
                    current.name.clone().into(),
                ],
            )
            .await;
        for record in retired {
            // The database's collation may compare case-insensitively; ownership is exact.
            if record.suite != suite
                || record.fixture.as_deref() != Some(owner)
                || record.created_at >= current.created_at
            {
                continue;
            }
            let previous = match record.holder.as_deref() {
                None => None,
                Some(holder) if holder != me && !crate::lease::is_alive(holder) => Some(holder),
                // Another live caller is building it.
                Some(_) => continue,
            };
            if self
                .swap_holder(&record.name, &record.instance, previous, Some(me))
                .await
                && let Err(error) = self.drop_claimed(&record, previous).await
            {
                tracing::warn!(%error, "failed to drop a renamed schema template");
            }
        }
    }
}

/// How long a clone retries while another session holds its template.
const TEMPLATE_BUSY_WINDOW: Duration = Duration::from_secs(30);

/// Undoes a create or build that did not finish. Runs from `Drop`, so a panicking build or a
/// cancelled future never leaves a row held by a live process (which nobody else may reclaim
/// until that process exits).
///
/// It acts only while this process still holds exactly its instance of the row: before the
/// row was written, or after the database was published, it does nothing. It drops the
/// database only if the row says Forge issued its `CREATE`.
struct Held {
    registry: Option<Registry>,
    name: String,
    instance: String,
}

impl Held {
    fn new(registry: &Registry, name: &str, instance: &str) -> Self {
        Self {
            registry: Some(registry.clone()),
            name: name.to_owned(),
            instance: instance.to_owned(),
        }
    }

    fn disarm(mut self) {
        self.registry = None;
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(registry) = self.registry.take() else {
            return;
        };
        let name = std::mem::take(&mut self.name);
        let instance = std::mem::take(&mut self.instance);
        // If this fails, the row stays held by this live process and is reclaimed after it
        // exits.
        crate::wait::finish_from_drop(
            "undoing an unfinished test database create",
            crate::lifecycle::DROP_CLEANUP_TIMEOUT,
            async move {
                let me = crate::lease::token();
                match registry.get(&name).await {
                    Some(record)
                        if record.instance == instance && record.holder.as_deref() == Some(me) =>
                    {
                        registry.drop_claimed(&record, Some(me)).await
                    }
                    _ => Ok(()),
                }
            },
        );
    }
}

fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX)
        })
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
    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    use std::time::Duration;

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
        let instance = super::new_instance();
        // Forge reserved the name and checked it was absent ...
        registry
            .insert(&Record {
                name: name.clone(),
                kind: Kind::Process,
                suite: "forge-registry-race".to_owned(),
                fixture: None,
                fingerprint: None,
                instance: instance.clone(),
                holder: Some(crate::lease::token().to_owned()),
                created: false,
                created_at: super::now_nanos(),
            })
            .await
            .unwrap();
        // ... then someone outside Forge created it before Forge's CREATE ran.
        let admin = sea_orm::Database::connect(&admin_url).await.unwrap();
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
            .await
            .unwrap();

        let attempt = std::panic::AssertUnwindSafe(async {
            let _held = Held::new(&registry, &name, &instance);
            registry.create_database(&instance, &name, None).await;
        })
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

    /// A dedicated `PostgreSQL` server, its registry, and an admin connection: nothing else
    /// sweeps or claims rows there, so these tests observe exactly their own steps.
    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    async fn postgres_registry(
        suite: &str,
    ) -> (
        crate::postgres::PostgresTestContainer,
        Registry,
        sea_orm::DatabaseConnection,
    ) {
        let suite = crate::suite::TestContainerSuite::new(suite);
        let server = crate::postgres::PostgresTestContainer::start_dedicated(&suite).await;
        let admin_url = server.admin_url().to_owned();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let registry = Registry::open(
            DbBackend::Postgres,
            admin_url.clone(),
            format!("{base}/{}", super::REGISTRY_DATABASE),
        )
        .await;
        let admin = sea_orm::Database::connect(&admin_url).await.unwrap();
        (server, registry, admin)
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn claims_pin_the_instance_that_was_read() {
        // Suite A's row is read, then the name is dropped and re-created by suite B. A claim
        // based on the stale read must miss, for drops and template rebuilds alike.
        let (_server, registry, admin) = postgres_registry("forge-registry-aba").await;
        let name = format!("aba_{}", uuid::Uuid::new_v4().simple());
        registry.create(&name, Kind::Shared, "suite-a", None).await;
        let stale = registry.get(&name).await.unwrap();
        registry.drop_shared(&name, "suite-a", None).await;
        registry.create(&name, Kind::Shared, "suite-b", None).await;

        let me = crate::lease::token();
        assert!(
            !registry
                .swap_holder(&name, &stale.instance, None, Some(me))
                .await
        );
        assert!(
            !registry
                .claim_template(&stale, None, "v2", &super::new_instance())
                .await
        );
        let current = registry.get(&name).await.unwrap();
        assert_eq!((current.suite.as_str(), current.holder), ("suite-b", None));
        assert!(registry.exists(&name).await);
        registry.drop_shared(&name, "suite-b", None).await;
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn an_undo_after_publication_leaves_the_database_alone() {
        use super::Held;
        // A guard that outlives the publish (for example a cancellation right after the
        // release committed) must not drop the published database.
        let (_server, registry, admin) = postgres_registry("forge-registry-late-undo").await;
        let name = format!("late_undo_{}", uuid::Uuid::new_v4().simple());
        let instance = registry.create(&name, Kind::Shared, "suite", None).await;
        drop(Held::new(&registry, &name, &instance));
        assert!(registry.exists(&name).await);
        assert_eq!(registry.get(&name).await.unwrap().instance, instance);
        registry.drop_shared(&name, "suite", None).await;
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn a_failed_sweep_drop_hands_the_row_back_for_a_retry() {
        use super::Record;
        use sea_orm::ConnectionTrait;
        let (_server, registry, admin) = postgres_registry("forge-registry-sweep-retry").await;
        let name = format!("undroppable_{}", uuid::Uuid::new_v4().simple());
        let gone = "0".repeat(32);
        // PostgreSQL refuses to drop a database marked as a template: a real, repeatable drop
        // failure.
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\" IS_TEMPLATE true"))
            .await
            .unwrap();
        registry
            .insert(&Record {
                name: name.clone(),
                kind: Kind::Process,
                suite: "gone-suite".to_owned(),
                fixture: None,
                fingerprint: None,
                instance: gone.clone(),
                holder: Some(gone.clone()),
                // Forge issued the CREATE; only then may a sweep drop it.
                created: true,
                created_at: super::now_nanos(),
            })
            .await
            .unwrap();

        // Other tests of this process sweep the same server; wait out a claim in flight.
        let settle = |expect_gone: bool| {
            let (registry, name, gone) = (&registry, &name, &gone);
            async move {
                Box::pin(crate::wait::wait_until(
                    Duration::from_secs(30),
                    Duration::from_millis(50),
                    || async {
                        Box::pin(registry.sweep()).await;
                        match registry.get(name).await {
                            None => expect_gone && !registry.exists(name).await,
                            Some(record) => {
                                !expect_gone && record.holder.as_deref() == Some(gone.as_str())
                            }
                        }
                    },
                ))
                .await
            }
        };
        assert!(
            Box::pin(settle(false)).await,
            "a failed drop hands the claim back to the gone holder, not to this live process"
        );
        assert!(registry.exists(&name).await);
        admin
            .execute_unprepared(&format!("ALTER DATABASE \"{name}\" IS_TEMPLATE false"))
            .await
            .unwrap();
        assert!(
            Box::pin(settle(true)).await,
            "a later sweep retries and drops it"
        );
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn a_reservation_of_a_gone_process_never_drops_what_exists_under_the_name() {
        use super::Record;
        use sea_orm::ConnectionTrait;
        // A process reserved the name and died before issuing CREATE; meanwhile something
        // outside Forge created a database under that name. The sweep only frees the name.
        let (_server, registry, admin) = postgres_registry("forge-registry-reservation").await;
        let name = format!("reserved_{}", uuid::Uuid::new_v4().simple());
        let gone = "0".repeat(32);
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
            .await
            .unwrap();
        registry
            .insert(&Record {
                name: name.clone(),
                kind: Kind::Process,
                suite: "gone-suite".to_owned(),
                fixture: None,
                fingerprint: None,
                instance: super::new_instance(),
                holder: Some(gone),
                created: false,
                created_at: super::now_nanos(),
            })
            .await
            .unwrap();
        Box::pin(registry.sweep()).await;
        assert!(
            registry.get(&name).await.is_none(),
            "the reservation is freed"
        );
        assert!(
            registry.exists(&name).await,
            "the foreign database survives"
        );
        admin
            .execute_unprepared(&format!("DROP DATABASE \"{name}\""))
            .await
            .unwrap();
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn a_handle_finishes_its_own_interrupted_drop() {
        // A cleanup cancelled after claiming the row leaves it held by this process; the
        // same handle's retry finishes the drop instead of reporting it as busy.
        let (_server, registry, admin) = postgres_registry("forge-registry-drop-retry").await;
        let name = format!("interrupted_{}", uuid::Uuid::new_v4().simple());
        let instance = registry.create(&name, Kind::Shared, "suite", None).await;
        assert!(
            registry
                .swap_holder(&name, &instance, None, Some(crate::lease::token()))
                .await
        );
        registry.drop_shared(&name, "suite", Some(&instance)).await;
        assert!(!registry.exists(&name).await);
        assert!(registry.get(&name).await.is_none());
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn a_rename_retires_only_older_templates_of_the_fixture() {
        use sea_orm::ConnectionTrait;
        // Two builds of one fixture under different names: the newer one survives whichever
        // finishes last, so concurrent versions never delete each other's template.
        let (_server, registry, admin) = postgres_registry("forge-registry-newest").await;
        let older = format!("older_{}", uuid::Uuid::new_v4().simple());
        let newer = format!("newer_{}", uuid::Uuid::new_v4().simple());
        let owner = ("suite", "fixture");
        Box::pin(registry.ensure_template(owner, &older, "v1", || async {})).await;
        Box::pin(registry.ensure_template(owner, &newer, "v2", || async {})).await;
        assert!(
            !registry.exists(&older).await,
            "the older template is retired"
        );
        // The older name built again is newer now, and retires the other.
        Box::pin(registry.ensure_template(owner, &older, "v1", || async {})).await;
        assert!(registry.exists(&older).await);
        assert!(!registry.exists(&newer).await);
        // A caller of the older contents that still finds its template (it was reserved
        // before the newer one) reuses it and never retires the newer one.
        Box::pin(registry.ensure_template(owner, &newer, "v2", || async {})).await;
        let current = registry.get(&newer).await.unwrap();
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{older}\""))
            .await
            .unwrap();
        registry
            .insert(&super::Record {
                name: older.clone(),
                kind: Kind::Template,
                suite: "suite".to_owned(),
                fixture: Some("suite/fixture".to_owned()),
                fingerprint: Some("v1".to_owned()),
                instance: super::new_instance(),
                holder: None,
                created: true,
                created_at: current.created_at - 1,
            })
            .await
            .unwrap();
        Box::pin(registry.ensure_template(owner, &older, "v1", || async {
            panic!("a matching template is reused, not rebuilt")
        }))
        .await;
        assert!(
            registry.exists(&newer).await,
            "an older build never retires a newer one"
        );
        // The newer build, in turn, retires the older one.
        Box::pin(registry.ensure_template(owner, &newer, "v2", || async {})).await;
        assert!(!registry.exists(&older).await);
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn copying_a_half_built_template_is_refused() {
        use super::Record;
        use futures::FutureExt;
        use sea_orm::ConnectionTrait;
        let (_server, registry, admin) = postgres_registry("forge-registry-half-built").await;
        let template = format!("half_{}", uuid::Uuid::new_v4().simple());
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{template}\""))
            .await
            .unwrap();
        let gone = "0".repeat(32);
        registry
            .insert(&Record {
                name: template.clone(),
                kind: Kind::Template,
                suite: "suite".to_owned(),
                fixture: Some("suite/fixture".to_owned()),
                fingerprint: Some("v1".to_owned()),
                instance: super::new_instance(),
                holder: Some(gone),
                created: true,
                created_at: super::now_nanos(),
            })
            .await
            .unwrap();
        let clone = format!("clone_{}", uuid::Uuid::new_v4().simple());
        let refused = std::panic::AssertUnwindSafe(registry.create(
            &clone,
            Kind::Process,
            "suite",
            Some(&template),
        ))
        .catch_unwind()
        .await;
        assert!(refused.is_err());
        assert!(!registry.exists(&clone).await);
        assert!(registry.get(&clone).await.is_none());
        admin.close().await.unwrap();
    }
}
