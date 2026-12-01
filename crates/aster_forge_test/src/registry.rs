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
//! - `holder` says who is responsible for the database right now, as `<lease>.<operation>`
//!   (see [`crate::lease`] and `Operation`): `<lease>.process` for a per-test database of a
//!   live process, and a running create, build, or drop operation for any other row while
//!   that operation runs. A settled shared database or template has no holder. A holder is
//!   gone when its process is gone, or, within this process, when its operation has ended
//!   (completed, cancelled, or panicked).
//!
//! Each step changes one row in one statement, so it is atomic on both backends without
//! transactions: `INSERT` reserves, `UPDATE ... WHERE instance = <read> AND holder IS NULL`
//! (or `= <gone holder>`) claims, and `DELETE ... WHERE holder = <this operation>` releases. A
//! database is dropped only by the operation that holds its row, and the row is deleted only
//! after the drop. Whatever is left held by a gone holder is claimed by the next sweep (at the
//! next start of the server), dropped if Forge created it, and deleted.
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
                let state = if holder_alive(holder) { "live" } else { "gone" };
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
                    holder VARCHAR(80) NULL,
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
    ///
    /// `MySQL` binds `?` by position, so the placeholders must appear as `$1, $2, ...` in order,
    /// once each, matching `values`; anything else is a bug that would bind silently wrong
    /// values there, so it panics on every backend.
    fn statement(&self, sql: &str, values: Vec<Value>) -> Statement {
        let mut converted = String::with_capacity(sql.len());
        let mut characters = sql.chars().peekable();
        let mut expected = 1_usize;
        while let Some(character) = characters.next() {
            if character == '$' {
                let mut digits = String::new();
                while let Some(digit) = characters.next_if(char::is_ascii_digit) {
                    digits.push(digit);
                }
                assert_eq!(
                    digits.parse::<usize>().ok(),
                    Some(expected),
                    "registry placeholders must appear in ascending order: {sql}"
                );
                expected += 1;
                converted.push('?');
            } else {
                converted.push(character);
            }
        }
        assert_eq!(
            expected - 1,
            values.len(),
            "registry statement binds a value per placeholder: {sql}"
        );
        let sql = match self.backend {
            DbBackend::MySql => converted,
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

    /// Claims `record` for `operation` when nobody live holds it: a settled row, or one whose
    /// holder (process or operation) is gone. Returns the previous holder on success.
    async fn claim(&self, record: &Record, operation: &Operation) -> Option<Option<String>> {
        let previous = match record.holder.as_deref() {
            None => None,
            Some(holder) if !holder_alive(holder) => Some(holder.to_owned()),
            Some(_) => return None,
        };
        self.swap_holder(
            &record.name,
            &record.instance,
            previous.as_deref(),
            Some(operation.holder()),
        )
        .await
        .then_some(previous)
    }

    /// Deletes the row of instance `instance` of `name` if `holder` holds it.
    async fn remove(&self, name: &str, instance: &str, holder: &str) {
        self.execute(
            "DELETE FROM resources WHERE name = $1 AND instance = $2 AND holder = $3",
            vec![name.into(), instance.into(), holder.into()],
        )
        .await;
    }

    /// Records whether Forge issued `CREATE DATABASE` for an instance `holder` holds.
    async fn mark_created(&self, name: &str, instance: &str, holder: &str, created: bool) {
        self.execute(
            "UPDATE resources SET created = $1 WHERE name = $2 AND instance = $3 AND holder = $4",
            vec![created.into(), name.into(), instance.into(), holder.into()],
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

    /// Drops a database `operation` claimed from `previous`, then deletes the row.
    ///
    /// If the drop fails, the claim goes back to `previous`, so the next caller (or the next
    /// sweep, for a gone holder) retries. If this is cancelled instead, the claim is held by
    /// an operation that no longer runs, which counts as gone, so anyone may take it over.
    ///
    /// A row that only reserved its name (Forge never issued `CREATE` for it) is deleted
    /// without a drop: whatever exists under the name was not created by Forge.
    async fn drop_claimed(
        &self,
        record: &Record,
        operation: &Operation,
        previous: Option<&str>,
    ) -> Result<(), String> {
        // Re-read under the claim: the row read before claiming may predate its `created`
        // mark (its previous holder may have issued `CREATE` meanwhile).
        let created = self.get(&record.name).await.is_some_and(|current| {
            current.instance == record.instance
                && current.holder.as_deref() == Some(operation.holder())
                && current.created
        });
        if created && let Err(error) = self.drop_database(&record.name).await {
            self.swap_holder(
                &record.name,
                &record.instance,
                Some(operation.holder()),
                previous,
            )
            .await;
            return Err(error);
        }
        self.remove(&record.name, &record.instance, operation.holder())
            .await;
        Ok(())
    }

    /// Creates `name` (optionally as a copy of `template`) for the instance `holder` holds.
    /// Retries for a while when another session holds the template.
    /// The row is marked as created before `CREATE` is sent, because a cancelled or failed
    /// statement may still commit.
    ///
    /// A name that turns out to exist was created outside Forge after the existence check, so
    /// it is not ours: the mark is taken back, so undoing only gives up the name, and this
    /// panics.
    async fn create_database(
        &self,
        (instance, holder): (&str, &str),
        name: &str,
        template: Option<&str>,
    ) -> Result<(), DbErr> {
        let sql = match template {
            Some(template) => format!(
                "CREATE DATABASE {} TEMPLATE {}",
                self.quote(name),
                self.quote(template)
            ),
            None => format!("CREATE DATABASE {}", self.quote(name)),
        };
        self.mark_created(name, instance, holder, true).await;
        let deadline = tokio::time::Instant::now() + TEMPLATE_BUSY_WINDOW;
        loop {
            match self.admin(&sql).await {
                Ok(()) => return Ok(()),
                Err(error) if crate::database::is_concurrent_create(&error) => {
                    self.mark_created(name, instance, holder, false).await;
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
                Err(error) => return Err(error),
            }
        }
    }

    /// Creates `name` for `suite`, records it, and returns its instance id. A per-test
    /// database ends up held by this process; a shared one is released once it exists.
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
        loop {
            let snapshot = match template {
                Some(template) => Some(self.settled(template).await),
                None => None,
            };
            // Armed before the row is written, so a cancellation at any later await point
            // gives back exactly this reservation (and nothing else).
            let held = Held::new(self, name, &new_instance());
            let record = Record {
                name: name.to_owned(),
                kind,
                suite: suite.to_owned(),
                fixture: None,
                fingerprint: None,
                instance: held.instance.clone(),
                holder: Some(held.operation.holder().to_owned()),
                created: false,
                created_at: now_nanos(),
            };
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
            let created = self
                .create_database((&record.instance, held.operation.holder()), name, template)
                .await;
            // A template rebuilt or replaced while it was being copied may have produced a
            // mixed copy, or made the copy fail (the old source was dropped): discard what was
            // made and copy again from the settled template.
            if let (Some(template), Some(snapshot)) = (template, snapshot.as_ref())
                && self.get(template).await.as_ref() != snapshot.as_ref()
            {
                drop(held);
                continue;
            }
            if let Err(error) = created {
                panic!(
                    "failed to create {} test database {name}: {error}",
                    self.service()
                );
            }
            let settled = (kind == Kind::Process).then(process_holder);
            self.swap_holder(
                name,
                &record.instance,
                Some(held.operation.holder()),
                settled.as_deref(),
            )
            .await;
            held.disarm();
            return record.instance;
        }
    }

    /// Drops the per-test database `instance` of this process; a no-op once it is gone.
    ///
    /// # Panics
    ///
    /// Panics when the drop fails (the row goes back to this process, so calling again
    /// retries), or when another live operation is dropping it right now (so the caller does
    /// not record a cleanup that has not happened).
    pub(crate) async fn drop_held(&self, name: &str, instance: &str) {
        let operation = Operation::start();
        let Some(record) = self
            .get(name)
            .await
            .filter(|record| record.instance == instance)
        else {
            return;
        };
        let mine = process_holder();
        // Held by this process, or by an earlier cleanup of it that was cancelled.
        let previous = match record.holder.as_deref() {
            Some(holder) if holder == mine => Some(holder.to_owned()),
            Some(holder) if holder_belongs_to_this_process(holder) && !holder_alive(holder) => {
                Some(holder.to_owned())
            }
            Some(holder) if holder_alive(holder) => panic!(
                "{} test database {name} is being dropped by another operation ({holder}); \
                 retry its cleanup",
                self.service()
            ),
            _ => return,
        };
        if self
            .swap_holder(
                name,
                instance,
                previous.as_deref(),
                Some(operation.holder()),
            )
            .await
        {
            self.drop_claimed(&record, &operation, Some(&mine))
                .await
                .unwrap_or_else(|error| panic!("{error}"));
        }
    }

    /// Drops a shared database or template of `suite` by name; with `instance`, only that
    /// instance (a no-op when the name is gone or belongs to a later database).
    ///
    /// # Panics
    ///
    /// Panics when the name belongs to another suite, is a per-test database, is being created,
    /// built, or dropped by a live operation, exists without a registry row, or the drop fails.
    pub(crate) async fn drop_shared(&self, name: &str, suite: &str, instance: Option<&str>) {
        let operation = Operation::start();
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
            assert!(
                record
                    .holder
                    .as_deref()
                    .is_none_or(|holder| !holder_alive(holder)),
                "{} test database {name} is being created, built, or dropped right now: {}",
                self.service(),
                record.describe()
            );
            if let Some(previous) = self.claim(&record, &operation).await {
                self.drop_claimed(&record, &operation, previous.as_deref())
                    .await
                    .unwrap_or_else(|error| panic!("{error}"));
                return;
            }
        }
    }

    /// Drops every database whose holder is gone. Best effort: a failed drop is logged and its
    /// row handed back to the gone holder, so the next start retries.
    pub(crate) async fn sweep(&self) {
        let operation = Operation::start();
        let held = self
            .records(
                "SELECT name, kind, suite, fixture, fingerprint, instance, holder, created, \
                 created_at FROM resources WHERE holder IS NOT NULL",
                Vec::new(),
            )
            .await;
        for record in held {
            if record.holder.as_deref().is_none_or(holder_alive) {
                continue;
            }
            if let Some(previous) = self.claim(&record, &operation).await {
                tracing::info!(database = %record.name, ?previous, "dropping test database of a gone holder");
                if let Err(error) = self
                    .drop_claimed(&record, &operation, previous.as_deref())
                    .await
                {
                    tracing::warn!(%error, "failed to drop a test database of a gone holder");
                }
            }
        }
    }

    /// Waits while a live operation creates or builds `name`; returns its settled row.
    ///
    /// # Panics
    ///
    /// Panics when the row was left unfinished by a gone holder (a half-built template or an
    /// interrupted create or drop): copying it could copy anything.
    async fn settled(&self, name: &str) -> Option<Record> {
        let deadline = tokio::time::Instant::now() + HOLDER_WAIT;
        loop {
            let record = self.get(name).await;
            let Some(holder) = record
                .as_ref()
                .filter(|record| record.kind != Kind::Process)
                .and_then(|record| record.holder.clone())
            else {
                return record;
            };
            assert!(
                holder_alive(&holder),
                "{} test template {name} was left unfinished by a gone holder ({holder}); \
                 build it with ensure_schema_template before copying it",
                self.service()
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} test database {name} was still being built after {}s",
                self.service(),
                HOLDER_WAIT.as_secs()
            );
            tokio::time::sleep(HOLDER_POLL).await;
        }
    }

    /// Returns the template `name` of `suite`/`fixture` with contents `fingerprint`, building
    /// it with `build` when it is missing, stale, or was left half-built by a gone holder.
    ///
    /// Concurrent callers for one template wait for the single builder. After the template is
    /// settled, older templates of the fixture under other names (left by a rename) are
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
        let deadline = tokio::time::Instant::now() + HOLDER_WAIT;
        let published;
        loop {
            // Armed before any write, pinned to the instance this call would own.
            let held = Held::new(self, name, &new_instance());
            match self.get(name).await {
                None => {
                    let record = Record {
                        name: name.to_owned(),
                        kind: Kind::Template,
                        suite: suite.to_owned(),
                        fixture: Some(owner.clone()),
                        fingerprint: Some(fingerprint.to_owned()),
                        instance: held.instance.clone(),
                        holder: Some(held.operation.holder().to_owned()),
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
                    if record.holder.is_none()
                        && record.fingerprint.as_deref() == Some(fingerprint)
                        && self.exists(name).await
                        // The database seen may belong to a later instance: reuse only if the
                        // row is still exactly the one that was checked.
                        && self.get(name).await.as_ref() == Some(&record)
                    {
                        held.disarm();
                        published = Some(record);
                        break;
                    }
                    if record.holder.as_deref().is_some_and(holder_alive) {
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
                    // Claim exactly the row validated above, under a fresh instance id, so a
                    // clone that overlapped the rebuild can tell its copy is stale.
                    if !self
                        .claim_template(
                            &record,
                            held.operation.holder(),
                            fingerprint,
                            &held.instance,
                        )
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
            if let Err(error) = self
                .create_database((&held.instance, held.operation.holder()), name, None)
                .await
            {
                panic!(
                    "failed to create {} test template {name}: {error}",
                    self.service()
                );
            }
            build().await;
            self.swap_holder(name, &held.instance, Some(held.operation.holder()), None)
                .await;
            published = self
                .get(name)
                .await
                .filter(|record| record.instance == held.instance && record.holder.is_none());
            held.disarm();
            break;
        }
        // Retire against the instance this call published or reused, never a re-read of the
        // name, which may already belong to something else.
        if let Some(published) = published {
            self.retire_renamed((suite, &owner), &published).await;
        }
    }

    async fn claim_template(
        &self,
        record: &Record,
        holder: &str,
        fingerprint: &str,
        instance: &str,
    ) -> bool {
        let values = |from: Option<&str>| {
            let mut values: Vec<Value> = vec![
                holder.into(),
                fingerprint.into(),
                instance.into(),
                now_nanos().into(),
                record.name.clone().into(),
                record.instance.clone().into(),
            ];
            if let Some(from) = from {
                values.push(from.into());
            }
            values
        };
        let affected = match record.holder.as_deref() {
            None => {
                self.execute(
                    "UPDATE resources SET holder = $1, fingerprint = $2, instance = $3, \
                     created_at = $4 WHERE name = $5 AND instance = $6 AND holder IS NULL",
                    values(None),
                )
                .await
            }
            Some(from) => {
                self.execute(
                    "UPDATE resources SET holder = $1, fingerprint = $2, instance = $3, \
                     created_at = $4 WHERE name = $5 AND instance = $6 AND holder = $7",
                    values(Some(from)),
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
    /// each other's template; the newest one wins. An older build that finishes after a newer
    /// one is left for the newer one's next call, which retires it.
    async fn retire_renamed(&self, (suite, owner): (&str, &str), current: &Record) {
        let operation = Operation::start();
        // Skip when the published instance is no longer current: the comparison base is gone.
        if self.get(&current.name).await.as_ref() != Some(current) {
            return;
        }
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
            if let Some(previous) = self.claim(&record, &operation).await
                && let Err(error) = self
                    .drop_claimed(&record, &operation, previous.as_deref())
                    .await
            {
                tracing::warn!(%error, "failed to drop a renamed schema template");
            }
        }
    }
}

/// How long a clone retries while another session holds its template.
const TEMPLATE_BUSY_WINDOW: Duration = Duration::from_secs(30);

/// Operations of this process that are running right now.
static ACTIVE_OPERATIONS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// One running registry operation (a create, build, or drop), and the holder token of the
/// rows it claims: `<lease token>.<operation id>`.
///
/// The process lease says whether the process is alive; the operation id says whether the
/// operation still runs. A cancelled or panicked operation unregisters itself when dropped, so
/// its claims count as gone even while the process lives: anyone, this process included, may
/// take them over. A process owns its per-test databases through `<lease token>.process`,
/// which lives exactly as long as the process.
struct Operation {
    holder: String,
    id: String,
}

impl Operation {
    fn start() -> Self {
        let id = new_instance();
        ACTIVE_OPERATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(id.clone());
        Self {
            holder: format!("{}.{id}", crate::lease::token()),
            id,
        }
    }

    fn holder(&self) -> &str {
        &self.holder
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        ACTIVE_OPERATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|id| *id != self.id);
    }
}

/// Holder token of this process's per-test databases.
fn process_holder() -> String {
    format!("{}.process", crate::lease::token())
}

fn holder_belongs_to_this_process(holder: &str) -> bool {
    holder
        .split_once('.')
        .is_some_and(|(lease, _)| lease == crate::lease::token())
}

/// Whether a holder token may still act: its process is alive and, for this process's own
/// operations, the operation still runs. Another live process's operations count as alive:
/// that process sweeps its own interrupted ones.
fn holder_alive(holder: &str) -> bool {
    let (lease, operation) = holder.split_once('.').unwrap_or((holder, "process"));
    if lease != crate::lease::token() {
        return crate::lease::is_alive(lease);
    }
    operation == "process"
        || ACTIVE_OPERATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|id| id == operation)
}

/// Undoes a create or build that did not finish. Runs from `Drop`, so a panicking build or a
/// cancelled future never leaves its row held.
///
/// It acts only while its operation still holds exactly its instance of the row: before the
/// row was written, or after the database was published, it does nothing. It drops the
/// database only if the row says Forge issued its `CREATE`. If the undo itself fails, the
/// operation still ends, so the row counts as held by a gone holder and the next sweep (of
/// this process or any other) finishes the job.
struct Held {
    registry: Option<Registry>,
    name: String,
    instance: String,
    operation: Operation,
}

impl Held {
    fn new(registry: &Registry, name: &str, instance: &str) -> Self {
        Self {
            registry: Some(registry.clone()),
            name: name.to_owned(),
            instance: instance.to_owned(),
            operation: Operation::start(),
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
        let holder = self.operation.holder().to_owned();
        crate::wait::finish_from_drop(
            "undoing an unfinished test database create",
            crate::lifecycle::DROP_CLEANUP_TIMEOUT,
            async move {
                // The row is this operation's, or was handed to the process by a publish whose
                // reply never arrived (the caller never got its handle): undo either.
                let process = process_holder();
                match registry.get(&name).await {
                    Some(record)
                        if record.instance == instance
                            && (record.holder.as_deref() == Some(holder.as_str())
                                || record.holder.as_deref() == Some(process.as_str())) =>
                    {
                        let current = record.holder.unwrap_or_default();
                        if record.created {
                            registry.drop_database(&name).await?;
                        }
                        registry.remove(&name, &instance, &current).await;
                        Ok(())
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
        let values = || vec![sea_orm::Value::from(0_i64); 3];
        assert_eq!(
            registry(DbBackend::Postgres).statement(sql, values()).sql,
            sql
        );
        assert_eq!(
            registry(DbBackend::MySql).statement(sql, values()).sql,
            "UPDATE resources SET holder = ? WHERE name = ? AND holder = ?"
        );
    }

    #[test]
    fn placeholders_out_of_order_or_miscounted_are_refused() {
        for backend in [DbBackend::Postgres, DbBackend::MySql] {
            let registry = registry(backend);
            for (sql, count) in [
                ("SET a = $1, b = $3 WHERE c = $2", 3),
                ("SET a = $1 WHERE b = $1", 2),
                ("SET a = $1", 2),
            ] {
                let values = vec![sea_orm::Value::from(0_i64); count];
                assert!(
                    std::panic::catch_unwind(|| registry.statement(sql, values)).is_err(),
                    "{sql}"
                );
            }
        }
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
        let held = Held::new(&registry, &name, &instance);
        let holder = held.operation.holder().to_owned();
        // Forge reserved the name and checked it was absent ...
        registry
            .insert(&Record {
                name: name.clone(),
                kind: Kind::Process,
                suite: "forge-registry-race".to_owned(),
                fixture: None,
                fingerprint: None,
                instance: instance.clone(),
                holder: Some(holder.clone()),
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
            let _held = held;
            registry
                .create_database((&instance, &holder), &name, None)
                .await
                .unwrap();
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
                .claim_template(
                    &stale,
                    &super::process_holder(),
                    "v2",
                    &super::new_instance()
                )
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
        // A cleanup cancelled after claiming the row leaves it held by an operation that no
        // longer runs; the same handle's retry takes it over instead of reporting it as busy.
        let (_server, registry, admin) = postgres_registry("forge-registry-drop-retry").await;
        let name = format!("interrupted_{}", uuid::Uuid::new_v4().simple());
        let instance = registry.create(&name, Kind::Shared, "suite", None).await;
        let interrupted = super::Operation::start();
        assert!(
            registry
                .swap_holder(&name, &instance, None, Some(interrupted.holder()))
                .await
        );
        drop(interrupted);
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

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn operations_not_processes_decide_whether_a_claim_is_live() {
        use super::{Operation, Record};
        use futures::FutureExt;
        use sea_orm::ConnectionTrait;
        let (_server, registry, admin) = postgres_registry("forge-registry-operations").await;
        let name = format!("operation_{}", uuid::Uuid::new_v4().simple());
        let instance = registry.create(&name, Kind::Shared, "suite", None).await;

        // A live operation of this very process holds the row: a second drop is refused, it
        // does not mistake the claim for its own.
        let running = Operation::start();
        assert!(
            registry
                .swap_holder(&name, &instance, None, Some(running.holder()))
                .await
        );
        let busy = std::panic::AssertUnwindSafe(registry.drop_shared(&name, "suite", None))
            .catch_unwind()
            .await;
        assert!(busy.is_err());
        assert!(registry.exists(&name).await);

        // Once that operation is gone (cancelled), the next sweep of this same process
        // finishes the drop.
        drop(running);
        Box::pin(registry.sweep()).await;
        assert!(!registry.exists(&name).await);
        assert!(registry.get(&name).await.is_none());

        // An unfinished row of a gone operation never blocks the name for the process's life.
        let interrupted = Operation::start();
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
            .await
            .unwrap();
        registry
            .insert(&Record {
                name: name.clone(),
                kind: Kind::Process,
                suite: "suite".to_owned(),
                fixture: None,
                fingerprint: None,
                instance: super::new_instance(),
                holder: Some(interrupted.holder().to_owned()),
                created: true,
                created_at: super::now_nanos(),
            })
            .await
            .unwrap();
        drop(interrupted);
        Box::pin(registry.sweep()).await;
        assert!(!registry.exists(&name).await);
        assert!(registry.get(&name).await.is_none());
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn a_claimed_drop_uses_the_create_mark_current_at_the_claim() {
        use super::{Operation, Record};
        use sea_orm::ConnectionTrait;
        // The sweep read the row before its holder marked CREATE and created the database.
        let (_server, registry, admin) = postgres_registry("forge-registry-stale-mark").await;
        let name = format!("stale_mark_{}", uuid::Uuid::new_v4().simple());
        let gone = "0".repeat(32);
        let stale = Record {
            name: name.clone(),
            kind: Kind::Process,
            suite: "suite".to_owned(),
            fixture: None,
            fingerprint: None,
            instance: super::new_instance(),
            holder: Some(gone.clone()),
            created: false,
            created_at: super::now_nanos(),
        };
        registry.insert(&stale).await.unwrap();
        registry
            .execute(
                "UPDATE resources SET created = $1 WHERE name = $2",
                vec![true.into(), name.clone().into()],
            )
            .await;
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
            .await
            .unwrap();

        let operation = Operation::start();
        let previous = registry.claim(&stale, &operation).await.expect("claimable");
        registry
            .drop_claimed(&stale, &operation, previous.as_deref())
            .await
            .unwrap();
        assert!(
            !registry.exists(&name).await,
            "the database Forge created is dropped"
        );
        assert!(registry.get(&name).await.is_none());
        admin.close().await.unwrap();
    }

    #[cfg(any(feature = "postgres", feature = "postgres-native-tls"))]
    #[tokio::test]
    async fn an_undo_after_a_publish_whose_reply_was_lost_removes_the_database() {
        use super::Held;
        // The publish that hands a per-test database to the process committed, but the create
        // was cancelled before it returned the handle: nobody could ever clean it up.
        let (_server, registry, admin) = postgres_registry("forge-registry-lost-reply").await;
        let name = format!("lost_reply_{}", uuid::Uuid::new_v4().simple());
        let instance = registry.create(&name, Kind::Process, "suite", None).await;
        assert_eq!(
            registry.get(&name).await.unwrap().holder,
            Some(super::process_holder())
        );
        drop(Held::new(&registry, &name, &instance));
        assert!(!registry.exists(&name).await);
        assert!(registry.get(&name).await.is_none());
        admin.close().await.unwrap();
    }
}
