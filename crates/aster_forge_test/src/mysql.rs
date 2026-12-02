//! Shared `MySQL` service, per-test databases and immutable schema templates.
//!
//! The API matches the `postgres` module. `MySQL` has no database-level `TEMPLATE` clause, so a
//! template here is a published schema whose DDL each per-test database replays: under a
//! `GET_LOCK` the first process builds the template database, writes its ready marker last, and
//! every process reads the published DDL (`SHOW CREATE TABLE`) once and caches it in memory.
//! A clone replays the DDL with foreign-key checks off and copies the rows of every non-empty
//! template table (for example `seaql_migrations`) server-side.
//!
//! Only tables are cloned. A template that contains views, triggers, stored routines or events
//! is refused with a panic naming them, instead of producing clones that silently lack them.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::{DatabaseBackend, DatabaseConnection};

use crate::database::{connect_with_retry, select_one};
use crate::docker::{ProbeFuture, ServiceCache, ServiceEndpoint, ServiceSpec};
use crate::inuse::UseLock;
use crate::resource::max_age;
use crate::server::{
    Admin, Backend, DatabaseGuard, UnpublishedBuild, acquire_template, create_database,
    database_url, reclaim_test_databases, short_hash,
};
use crate::template::{ParsedTemplate, TemplateNames, TemplateSpec, template_names};

const MYSQL_PORT: u16 = 3306;
/// Table-definition cache of the shared `MySQL` server. Large suites create hundreds of schemas
/// concurrently; the default cache is too small and exhausts prepared-statement reprepares.
pub const MYSQL_TEST_TABLE_DEFINITION_CACHE: u64 = 32_768;
/// Maximum connections of the shared `MySQL` server, for process-per-test connection pools.
pub const MYSQL_TEST_MAX_CONNECTIONS: u64 = 1_024;
/// Non-root test user with all privileges, used by per-test database URLs.
pub const MYSQL_TEST_USER: &str = "aster";
/// Password of [`MYSQL_TEST_USER`].
pub const MYSQL_TEST_PASSWORD: &str = "asterpass";
const ROOT_PASSWORD: &str = "rootpass";
const READY_TABLE: &str = "forge_template";
/// How long a builder waits for another process's build of the same template.
const FAMILY_LOCK_TIMEOUT_SECONDS: u32 = 600;
/// Metadata-lock wait of a drop, below the guard's drop timeout so a stuck drop reports.
const DROP_LOCK_WAIT_SECONDS: u32 = 20;

/// Container configuration of the shared `MySQL` service. The tuning lives in the server command
/// line, so it survives restarts and is part of the fingerprint.
#[must_use]
pub fn service_spec() -> ServiceSpec {
    ServiceSpec {
        service: "mysql",
        image: "mysql",
        tag: "8.4",
        cmd: vec![
            format!("--table-definition-cache={MYSQL_TEST_TABLE_DEFINITION_CACHE}"),
            format!("--max-connections={MYSQL_TEST_MAX_CONNECTIONS}"),
            "--skip-log-bin".to_owned(),
            "--innodb-flush-log-at-trx-commit=0".to_owned(),
        ],
        env: vec![format!("MYSQL_ROOT_PASSWORD={ROOT_PASSWORD}")],
        ports: vec![MYSQL_PORT],
        shm_size: None,
        probe,
    }
}

fn probe(endpoint: ServiceEndpoint) -> ProbeFuture {
    Box::pin(async move { select_one(&root_url(endpoint.port(MYSQL_PORT))).await })
}

fn root_url(port: u16) -> String {
    format!("mysql://root:{ROOT_PASSWORD}@127.0.0.1:{port}/mysql")
}

/// The `MySQL` side of the shared database protocol.
#[derive(Debug)]
pub(crate) struct MySql;

impl Backend for MySql {
    const NAME: &'static str = "MySQL";
    const SQL: DatabaseBackend = DatabaseBackend::MySql;
    const TEMPLATE_BACKEND: &'static str = "mysql";
    const LIST_DATABASES: &'static str =
        "SELECT schema_name FROM information_schema.schemata WHERE schema_name LIKE ?";

    fn quote(identifier: &str) -> String {
        format!("`{}`", identifier.replace('`', "``"))
    }

    async fn drop_database(admin: &Admin<Self>, name: &str) -> Result<(), String> {
        // `DROP DATABASE` waits for the metadata locks of open transactions in the database,
        // including the dropping test's own on a current-thread runtime, which cannot make
        // progress while its guard drops. End those sessions first: the ones using it as their
        // default database, and the ones holding a metadata lock on something in it from
        // another default database.
        let sessions: Vec<i64> = admin
            .try_column(
                "SELECT CAST(processlist_id AS SIGNED) FROM performance_schema.threads \
                 WHERE processlist_db = ? AND processlist_id <> CONNECTION_ID() \
                 UNION SELECT CAST(t.processlist_id AS SIGNED) \
                 FROM performance_schema.metadata_locks m \
                 JOIN performance_schema.threads t ON t.thread_id = m.owner_thread_id \
                 WHERE m.object_schema = ? AND t.processlist_id IS NOT NULL \
                 AND t.processlist_id <> CONNECTION_ID()",
                vec![name.into(), name.into()],
            )
            .await?;
        for session in sessions {
            // Already gone is fine.
            let _ = admin.try_execute(&format!("KILL {session}")).await;
        }
        admin
            .try_execute(&format!(
                "SET SESSION lock_wait_timeout = {DROP_LOCK_WAIT_SECONDS}"
            ))
            .await?;
        admin
            .try_execute(&format!("DROP DATABASE IF EXISTS {}", Self::quote(name)))
            .await
    }

    async fn lock_family(admin: &Admin<Self>, family: &str) {
        let lock = build_lock_name(family);
        let acquired: Option<i64> = admin
            .scalar(
                &format!("SELECT GET_LOCK('{lock}', {FAMILY_LOCK_TIMEOUT_SECONDS})"),
                Vec::new(),
            )
            .await;
        match acquired {
            Some(1) => {}
            Some(_) => {
                let holder: Option<i64> = admin
                    .scalar(&format!("SELECT IS_USED_LOCK('{lock}')"), Vec::new())
                    .await;
                panic!(
                    "waited {FAMILY_LOCK_TIMEOUT_SECONDS} s for the template build lock {lock} of \
                     {family}, held by MySQL connection {holder:?} (see SHOW PROCESSLIST)"
                );
            }
            None => panic!(
                "GET_LOCK('{lock}') for the template family {family} returned NULL: the server \
                 reported an error (the session was killed, or ran out of memory)"
            ),
        }
    }

    async fn try_lock_family(admin: &Admin<Self>, family: &str) -> bool {
        admin
            .scalar::<i64>(
                &format!("SELECT GET_LOCK('{}', 0)", build_lock_name(family)),
                Vec::new(),
            )
            .await
            == Some(1)
    }

    async fn unlock_family(admin: &Admin<Self>, family: &str) {
        admin
            .execute(&format!(
                "SELECT RELEASE_LOCK('{}')",
                build_lock_name(family)
            ))
            .await;
    }

    async fn holds_family(admin: &Admin<Self>, family: &str) -> bool {
        admin
            .scalar::<i64>(
                "SELECT CAST(IS_USED_LOCK(?) = CONNECTION_ID() AS SIGNED)",
                vec![build_lock_name(family).into()],
            )
            .await
            == Some(1)
    }

    async fn is_published(admin: &Admin<Self>, name: &str, _parsed: &ParsedTemplate) -> bool {
        let marker: Option<i64> = admin
            .scalar(
                "SELECT COUNT(*) FROM information_schema.tables \
                 WHERE table_schema = ? AND table_name = ?",
                vec![name.into(), READY_TABLE.into()],
            )
            .await;
        if marker.unwrap_or(0) == 0 {
            return false;
        }
        admin
            .scalar::<i64>(
                &format!(
                    "SELECT COUNT(*) FROM {}.{READY_TABLE} WHERE ready = 1",
                    Self::quote(name)
                ),
                Vec::new(),
            )
            .await
            .unwrap_or(0)
            > 0
    }

    async fn in_use(admin: &Admin<Self>, template: &str) -> bool {
        admin
            .scalar::<i64>(
                &format!(
                    "SELECT COUNT(*) FROM performance_schema.metadata_locks \
                     WHERE object_type = 'USER LEVEL LOCK' AND lock_status = 'GRANTED' \
                     AND object_name LIKE 'ftu\\_{}\\_%'",
                    short_hash(template)
                ),
                Vec::new(),
            )
            .await
            .unwrap_or(0)
            > 0
    }

    fn use_lock(admin_url: &str, template: &str) -> UseLock {
        UseLock::MySql {
            url: admin_url.to_owned(),
            prefix: use_lock_prefix(template),
        }
    }

    async fn begin_build(admin: &Admin<Self>, names: &TemplateNames, now: u64) -> UnpublishedBuild {
        // Built under its final name; the ready marker, set last, publishes it.
        let database = names.published_at(now);
        let quoted = Self::quote(&database);
        admin.execute(&format!("CREATE DATABASE {quoted}")).await;
        admin
            .execute(&format!(
                "CREATE TABLE {quoted}.{READY_TABLE} (ready TINYINT NOT NULL)"
            ))
            .await;
        admin
            .execute(&format!("INSERT INTO {quoted}.{READY_TABLE} VALUES (0)"))
            .await;
        UnpublishedBuild {
            published: database.clone(),
            database,
        }
    }

    async fn publish(admin: &Admin<Self>, build: UnpublishedBuild) -> String {
        // Refused before the ready marker: an unpublished build is dropped and rebuilt by the
        // next builder instead of being served to every process.
        let unsupported = unsupported_objects(admin, &build.database).await;
        assert!(
            unsupported.is_empty(),
            "MySQL template {} contains objects its clones cannot reproduce: {}. Per-test \
             databases replay tables only; create these objects in the test itself, or use \
             PostgreSQL, whose clones copy the whole database",
            build.database,
            unsupported.join(", ")
        );
        admin
            .execute(&format!(
                "UPDATE {}.{READY_TABLE} SET ready = 1",
                Self::quote(&build.database)
            ))
            .await;
        build.published
    }
}

/// `GET_LOCK` name of a template family's build lock (`ftb_<16 hex>`, frozen).
fn build_lock_name(family: &str) -> String {
    format!("ftb_{}", short_hash(family))
}

/// The "in use" lock name prefix of a template (`ftu_<16 hex>_`, frozen); each keeper session
/// appends its own 12-hex id, so a full name is unique per session.
fn use_lock_prefix(template: &str) -> String {
    format!("ftu_{}_", short_hash(template))
}

/// Handle to the machine-wide shared `MySQL` service.
#[derive(Clone, Debug)]
pub struct MysqlService {
    root_url: String,
    user_base: String,
}

/// Ensures the shared `MySQL` container and returns its handle.
///
/// The first call for a container in a process ensures and health-checks it, ensures the
/// [`MYSQL_TEST_USER`] account, and reclaims per-test databases older than
/// [`crate::resource::max_age`]; later calls return the cached handle while the same container
/// is still running.
///
/// # Panics
///
/// Panics when Docker or the service is unusable.
pub async fn mysql() -> MysqlService {
    static SERVICE: ServiceCache<MysqlService> = ServiceCache::new();
    SERVICE
        .get(&service_spec(), |endpoint| async move {
            let port = endpoint.port(MYSQL_PORT);
            let service = MysqlService {
                root_url: root_url(port),
                user_base: format!(
                    "mysql://{MYSQL_TEST_USER}:{MYSQL_TEST_PASSWORD}@127.0.0.1:{port}"
                ),
            };
            let root = Admin::<MySql>::connect(&service.root_url).await;
            for sql in [
                format!(
                    "CREATE USER IF NOT EXISTS '{MYSQL_TEST_USER}'@'%' \
                     IDENTIFIED BY '{MYSQL_TEST_PASSWORD}'"
                ),
                format!("GRANT ALL PRIVILEGES ON *.* TO '{MYSQL_TEST_USER}'@'%'"),
            ] {
                root.execute(&sql).await;
            }
            root.close().await;
            service.reclaim_test_databases(max_age()).await;
            service
        })
        .await
}

/// Isolated per-test `MySQL` database, dropped with the guard (see
/// `postgres::PostgresDatabase` for the cleanup contract). Sessions still using the database
/// when it is dropped are killed first, so an open transaction cannot block the drop.
#[derive(Debug)]
pub struct MysqlDatabase {
    guard: DatabaseGuard<MySql>,
}

/// A published, immutable schema template and its cached DDL.
#[derive(Clone, Debug)]
pub struct MysqlTemplate {
    name: String,
    snapshot: Arc<Snapshot>,
}

#[derive(Debug)]
struct Snapshot {
    /// The template database's default character set and collation, applied to a clone before
    /// its tables, so tables a test creates without an explicit collation match the template.
    character_set: String,
    collation: String,
    create_tables: Vec<String>,
    /// Non-empty tables with their stored (non-generated) columns, in table order.
    tables_with_rows: Vec<(String, Vec<String>)>,
}

impl MysqlTemplate {
    /// Template database name, `<product>_tpl_<fingerprint>_<created>`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl MysqlService {
    /// Root URL of the `mysql` system database.
    #[must_use]
    pub fn root_url(&self) -> &str {
        &self.root_url
    }

    /// URL of database `name` for [`MYSQL_TEST_USER`].
    #[must_use]
    pub fn database_url(&self, name: &str) -> String {
        format!("{}/{name}", self.user_base)
    }

    /// Creates an empty per-test database.
    ///
    /// # Panics
    ///
    /// Panics when the root connection or `CREATE DATABASE` fails.
    pub async fn database(&self) -> MysqlDatabase {
        MysqlDatabase {
            guard: create_database(&self.root_url, |name| self.database_url(name)).await,
        }
    }

    /// Creates a per-test database from a published template: replays its DDL with foreign-key
    /// checks off, then copies the rows of its non-empty tables. The template cannot be swept
    /// meanwhile: this process holds its "in use" lock from [`Self::template`] until it exits.
    ///
    /// # Panics
    ///
    /// Panics when a statement fails.
    pub async fn database_from(&self, template: &MysqlTemplate) -> MysqlDatabase {
        let database = self.database().await;
        let connection =
            Admin::<MySql>::connect(&database_url(&self.root_url, database.name())).await;
        connection
            .execute(&format!(
                "ALTER DATABASE {} CHARACTER SET {} COLLATE {}",
                MySql::quote(database.name()),
                template.snapshot.character_set,
                template.snapshot.collation
            ))
            .await;
        connection.execute("SET FOREIGN_KEY_CHECKS = 0").await;
        // DDL replays with the server's session defaults, the same ones the template build used
        // (including `innodb_ft_enable_stopword`, which FULLTEXT indexes capture at creation).
        for create_table in &template.snapshot.create_tables {
            connection.execute(create_table).await;
        }
        if !template.snapshot.tables_with_rows.is_empty() {
            // A seeded 0 in an AUTO_INCREMENT column is copied as 0, not renumbered.
            connection
                .execute(
                    "SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',NO_AUTO_VALUE_ON_ZERO')",
                )
                .await;
            for (table, columns) in &template.snapshot.tables_with_rows {
                // An explicit column list: generated columns are computed by the target, and
                // invisible columns are not part of `SELECT *`.
                let columns = columns
                    .iter()
                    .map(|column| MySql::quote(column))
                    .collect::<Vec<_>>()
                    .join(", ");
                connection
                    .execute(&format!(
                        "INSERT INTO {} ({columns}) SELECT {columns} FROM {}.{}",
                        MySql::quote(table),
                        MySql::quote(&template.name),
                        MySql::quote(table)
                    ))
                    .await;
            }
        }
        connection.execute("SET FOREIGN_KEY_CHECKS = 1").await;
        connection.close().await;
        database
    }

    /// Returns the published template for `spec`, building it first if no process has.
    ///
    /// The builder holds the family's `GET_LOCK` on a pinned session (released by the server if
    /// the builder dies; waiting for it ends after ten minutes with a panic naming the holder),
    /// creates `<product>_tpl_<fingerprint>_<now>` with an unready marker row, runs `build`
    /// against it, and marks it ready last. Under the lock, databases of the family without the
    /// ready marker belong to a dead builder and are dropped. The DDL of a published template is
    /// read once per process and cached by its name (a rebuild gets a new name).
    ///
    /// Before releasing the family lock, this process takes the template's "in use" lock for the
    /// rest of its life. Afterwards, templates of the same product with another fingerprint are
    /// swept: unpublished ones always, published ones once their name is older than
    /// [`crate::resource::max_age`] and no process holds them in use, each while holding its
    /// family lock.
    ///
    /// # Panics
    ///
    /// Panics for an invalid spec, failed statements, a panicking `build`, a build lock that
    /// stays held for ten minutes, or a template with views, triggers, routines or events.
    pub async fn template<F, Fut>(&self, spec: TemplateSpec<'_>, build: F) -> MysqlTemplate
    where
        F: FnOnce(DatabaseConnection) -> Fut,
        Fut: Future<Output = ()>,
    {
        static SNAPSHOTS: Mutex<Option<HashMap<String, Arc<Snapshot>>>> = Mutex::new(None);
        let names = template_names(&spec, MySql::TEMPLATE_BACKEND);
        let name = acquire_template::<MySql, _, _>(&self.root_url, &names, build).await;
        let cached = SNAPSHOTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|snapshots| snapshots.get(&name).cloned());
        let snapshot = if let Some(snapshot) = cached {
            snapshot
        } else {
            // This process holds the template in use, so no sweep drops it meanwhile.
            let root = Admin::<MySql>::connect(&self.root_url).await;
            let snapshot = Arc::new(read_snapshot(&root, &name).await);
            root.close().await;
            SNAPSHOTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(HashMap::new)
                .insert(name.clone(), Arc::clone(&snapshot));
            snapshot
        };
        MysqlTemplate { name, snapshot }
    }

    /// Drops per-test databases (Forge names only) older than `max_age`, never younger than
    /// [`crate::resource::MIN_MAX_AGE`]; see `postgres::PostgresService::reclaim_test_databases`.
    ///
    /// # Panics
    ///
    /// Panics when the catalog query or a drop fails.
    pub async fn reclaim_test_databases(&self, max_age: Duration) -> Vec<String> {
        reclaim_test_databases::<MySql>(&self.root_url, max_age).await
    }
}

impl MysqlDatabase {
    /// Database name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.guard.name()
    }

    /// Connection URL for [`MYSQL_TEST_USER`].
    #[must_use]
    pub fn url(&self) -> &str {
        self.guard.url()
    }

    /// Connects, retrying while the server becomes ready.
    ///
    /// # Panics
    ///
    /// Panics when no connection succeeds before the readiness timeout.
    pub async fn connect(&self) -> DatabaseConnection {
        connect_with_retry(self.url(), MySql::NAME).await
    }

    /// Drops the database now, killing sessions still using it.
    ///
    /// # Panics
    ///
    /// Panics when the root connection or the drop fails.
    pub async fn cleanup(self) {
        self.guard.cleanup().await;
    }
}

/// Views, triggers, routines and events of a template database: objects a clone made from table
/// DDL cannot reproduce.
async fn unsupported_objects(admin: &Admin<MySql>, name: &str) -> Vec<String> {
    admin
        .column(
            "SELECT CONCAT('view ', table_name) FROM information_schema.views \
             WHERE table_schema = ? \
             UNION ALL SELECT CONCAT('trigger ', trigger_name) FROM information_schema.triggers \
             WHERE trigger_schema = ? \
             UNION ALL SELECT CONCAT(LOWER(routine_type), ' ', routine_name) \
             FROM information_schema.routines WHERE routine_schema = ? \
             UNION ALL SELECT CONCAT('event ', event_name) FROM information_schema.events \
             WHERE event_schema = ?",
            vec![name.into(), name.into(), name.into(), name.into()],
        )
        .await
}

/// A default (character set or collation) of database `name`, spliced into `ALTER DATABASE`
/// unquoted, so it is checked to be a plain server-provided name.
async fn schema_default(admin: &Admin<MySql>, name: &str, column: &str) -> String {
    let value: String = admin
        .value_at(
            &format!("SELECT {column} FROM information_schema.schemata WHERE schema_name = ?"),
            vec![name.into()],
            0,
        )
        .await
        .unwrap_or_else(|| panic!("template {name} has no schema row"));
    assert!(
        value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
        "unexpected {column} {value:?} of template {name}"
    );
    value
}

/// Reads the DDL and copy plan of a published template (checked for unsupported objects when
/// it was published).
async fn read_snapshot(admin: &Admin<MySql>, name: &str) -> Snapshot {
    let quoted = MySql::quote(name);
    let tables: Vec<String> = admin
        .column(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = ? AND table_type = 'BASE TABLE' AND table_name <> ? \
             ORDER BY table_name",
            vec![name.into(), READY_TABLE.into()],
        )
        .await;
    let mut snapshot = Snapshot {
        character_set: schema_default(admin, name, "default_character_set_name").await,
        collation: schema_default(admin, name, "default_collation_name").await,
        create_tables: Vec::with_capacity(tables.len()),
        tables_with_rows: Vec::new(),
    };
    for table in tables {
        let create_table: String = admin
            .value_at(
                &format!("SHOW CREATE TABLE {quoted}.{}", MySql::quote(&table)),
                Vec::new(),
                1,
            )
            .await
            .unwrap_or_else(|| panic!("SHOW CREATE TABLE {table} returned no row"));
        snapshot.create_tables.push(create_table);
        let has_rows: Option<i64> = admin
            .scalar(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM {quoted}.{})",
                    MySql::quote(&table)
                ),
                Vec::new(),
            )
            .await;
        if has_rows.unwrap_or(0) != 0 {
            let columns = admin
                .column(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_schema = ? AND table_name = ? \
                     AND extra NOT LIKE '%STORED GENERATED%' \
                     AND extra NOT LIKE '%VIRTUAL GENERATED%' ORDER BY ordinal_position",
                    vec![name.into(), table.clone().into()],
                )
                .await;
            snapshot.tables_with_rows.push((table, columns));
        }
    }
    snapshot
}

/// Real-Docker contract tests against the shared `MySQL` service (run in CI).
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sea_orm::{ConnectionTrait, Statement};

    use super::*;
    use crate::docker::unix_now;
    use crate::inuse;
    use crate::pause::Pause;
    use crate::server::publish_under_lock;
    use crate::wait::wait_until;

    fn product() -> String {
        format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
    }

    async fn root(service: &MysqlService) -> Admin<MySql> {
        Admin::connect(service.root_url()).await
    }

    async fn exists(service: &MysqlService, name: &str) -> bool {
        let root = root(service).await;
        let found = root
            .databases_with_prefix(name)
            .await
            .iter()
            .any(|found| found == name);
        root.close().await;
        found
    }

    async fn drop_named(service: &MysqlService, name: &str) {
        let root = root(service).await;
        MySql::drop_database(&root, name).await.expect("drop");
        root.close().await;
    }

    async fn create_named(service: &MysqlService, name: &str) {
        let root = root(service).await;
        root.execute(&format!("CREATE DATABASE {}", MySql::quote(name)))
            .await;
        root.close().await;
    }

    /// Parent/child tables with a foreign key, a FULLTEXT index and one seeded row.
    fn counting_build(
        runs: &Arc<AtomicUsize>,
    ) -> impl FnOnce(DatabaseConnection) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send
    {
        let runs = Arc::clone(runs);
        move |db| {
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                for sql in [
                    // A non-default database collation, which clones must keep.
                    "ALTER DATABASE CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
                    "CREATE TABLE parent (id BIGINT PRIMARY KEY, title VARCHAR(64), \
                     title_upper VARCHAR(64) AS (UPPER(title)) STORED, \
                     secret VARCHAR(16) NOT NULL DEFAULT 's' INVISIBLE, \
                     ref_id VARCHAR(36) NOT NULL DEFAULT (UUID()), \
                     FULLTEXT INDEX ft_title (title) WITH PARSER ngram)",
                    "CREATE TABLE child (id BIGINT PRIMARY KEY, parent_id BIGINT NOT NULL, \
                     CONSTRAINT fk_child_parent FOREIGN KEY (parent_id) REFERENCES parent (id))",
                    "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT, FULLTEXT INDEX ft_body (body))",
                    "INSERT INTO notes VALUES (1, 'the quick brown fox')",
                    "INSERT INTO parent (id, title, secret, ref_id) \
                     VALUES (7, 'seeded', 'kept', 'fixed-ref')",
                ] {
                    db.execute_unprepared(sql).await.expect("template build");
                }
            })
        }
    }

    #[tokio::test]
    async fn per_test_databases_are_dropped_by_cleanup_and_by_drop() {
        let service = mysql().await;
        let explicit = service.database().await;
        let name = explicit.name().to_owned();
        let connection = explicit.connect().await;
        connection
            .execute_unprepared("SELECT 1")
            .await
            .expect("test user can connect");
        connection.close().await.expect("close");
        explicit.cleanup().await;
        assert!(!exists(&service, &name).await);
        let dropped = service.database().await;
        let name = dropped.name().to_owned();
        drop(dropped);
        assert!(!exists(&service, &name).await);
    }

    #[tokio::test]
    async fn the_age_sweep_drops_only_old_forge_databases() {
        let service = mysql().await;
        let random = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let old = format!("forge_t_{}_{random}", unix_now() - 7 * 3_600);
        let fresh = format!("forge_t_{}_{random}", unix_now());
        let foreign = format!("asterdrive_it_{random}");
        for name in [&old, &fresh, &foreign] {
            create_named(&service, name).await;
        }
        // Another process may reclaim `old` first; the end state is what matters.
        let dropped = service
            .reclaim_test_databases(Duration::from_hours(6))
            .await;
        assert!(!dropped.contains(&fresh), "{dropped:?}");
        assert!(!exists(&service, &old).await);
        for name in [&fresh, &foreign] {
            assert!(exists(&service, name).await);
            drop_named(&service, name).await;
        }
    }

    #[tokio::test]
    async fn templates_are_built_once_and_cloned_with_keys_indexes_and_rows() {
        let service = mysql().await;
        let product = product();
        let runs = Arc::new(AtomicUsize::new(0));
        let template = service
            .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
            .await;
        let again = service
            .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
            .await;
        assert_eq!(template.name(), again.name());
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let clone = service.database_from(&template).await;
        let connection = clone.connect().await;
        let rows = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::MySql,
                "SELECT COUNT(*) FROM parent WHERE MATCH(title) AGAINST ('seed')",
            ))
            .await
            .expect("fulltext query")
            .and_then(|row| row.try_get_by_index::<i64>(0).ok());
        assert_eq!(rows, Some(1), "rows and the FULLTEXT index are cloned");
        let copied = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::MySql,
                "SELECT CONCAT(title_upper, '/', secret, '/', ref_id) FROM parent WHERE id = 7",
            ))
            .await
            .expect("generated and invisible columns")
            .and_then(|row| row.try_get_by_index::<String>(0).ok());
        assert_eq!(
            copied.as_deref(),
            Some("SEEDED/kept/fixed-ref"),
            "generated columns are recomputed; invisible columns and columns with expression \
             defaults are copied"
        );
        // The default-parser FULLTEXT index answers like the template's (same stopword setting).
        let root_url = service.root_url().to_owned();
        let stopword_matches = |database: String| {
            let root_url = root_url.clone();
            async move {
                let connection = Admin::<MySql>::connect(&database_url(&root_url, &database)).await;
                let count: Option<i64> = connection
                    .scalar(
                        "SELECT COUNT(*) FROM notes WHERE MATCH(body) AGAINST ('the')",
                        Vec::new(),
                    )
                    .await;
                connection.close().await;
                count
            }
        };
        assert_eq!(
            stopword_matches(clone.name().to_owned()).await,
            stopword_matches(template.name().to_owned()).await
        );
        let orphan = connection
            .execute_unprepared("INSERT INTO child VALUES (1, 999)")
            .await;
        assert!(orphan.is_err(), "the foreign key is cloned and enforced");
        let marker = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::MySql,
                format!(
                    "SELECT COUNT(*) FROM information_schema.tables \
                     WHERE table_schema = DATABASE() AND table_name = '{READY_TABLE}'"
                ),
            ))
            .await
            .expect("marker query")
            .and_then(|row| row.try_get_by_index::<i64>(0).ok());
        assert_eq!(marker, Some(0), "the ready marker is not cloned");
        connection
            .execute_unprepared("CREATE TABLE created_by_the_test (name VARCHAR(16))")
            .await
            .expect("create table");
        let collation = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::MySql,
                "SELECT table_collation FROM information_schema.tables \
                 WHERE table_schema = DATABASE() AND table_name = 'created_by_the_test'",
            ))
            .await
            .expect("collation query")
            .and_then(|row| row.try_get_by_index::<String>(0).ok());
        assert_eq!(
            collation.as_deref(),
            Some("utf8mb4_bin"),
            "the template's default collation is cloned"
        );
        connection.close().await.expect("close");
        clone.cleanup().await;
        drop_named(&service, template.name()).await;
    }

    async fn waiting_on_lock(service: &MysqlService, family: &str) -> bool {
        let root = root(service).await;
        let waiting: Option<i64> = root
            .scalar(
                "SELECT COUNT(*) FROM performance_schema.metadata_locks \
                 WHERE object_type = 'USER LEVEL LOCK' AND object_name = ? \
                 AND lock_status = 'PENDING'",
                vec![build_lock_name(family).into()],
            )
            .await;
        root.close().await;
        waiting.unwrap_or(0) > 0
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_builders_build_one_template() {
        let service = mysql().await;
        let product = product();
        let names = template_names(&TemplateSpec::new(&product, "v1"), MySql::TEMPLATE_BACKEND);
        let runs = Arc::new(AtomicUsize::new(0));
        let pause = Pause::arm(format!("template.build_locked:{}", names.family));
        let first = tokio::spawn({
            let (service, product, runs) = (service.clone(), product.clone(), Arc::clone(&runs));
            async move {
                service
                    .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
                    .await
                    .name()
                    .to_owned()
            }
        });
        pause.reached().await;
        let second = tokio::spawn({
            let (service, product, runs) = (service.clone(), product.clone(), Arc::clone(&runs));
            async move {
                service
                    .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
                    .await
                    .name()
                    .to_owned()
            }
        });
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
                waiting_on_lock(&service, &names.family)
            })
            .await
        );
        pause.release();
        let first = first.await.expect("first");
        assert_eq!(first, second.await.expect("second"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop_named(&service, &first).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_build_is_recovered() {
        let service = mysql().await;
        let product = product();
        let names = template_names(&TemplateSpec::new(&product, "v1"), MySql::TEMPLATE_BACKEND);
        let pause = Pause::arm(format!("template.before_publish:{}", names.family));
        let builder = tokio::spawn({
            let (service, product) = (service.clone(), product.clone());
            async move {
                service
                    .template(TemplateSpec::new(&product, "v1"), |_db| async {})
                    .await
                    .name()
                    .to_owned()
            }
        });
        pause.reached().await;
        builder.abort();
        assert!(builder.await.expect_err("cancelled").is_cancelled());
        drop(pause);
        let runs = Arc::new(AtomicUsize::new(0));
        let template = service
            .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
            .await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "the unpublished build is rebuilt"
        );
        drop_named(&service, template.name()).await;
    }

    /// Builds a template of `spec` created at `created` without holding it in use, as a process
    /// that has since exited would have left it.
    async fn template_left_behind(
        service: &MysqlService,
        spec: TemplateSpec<'_>,
        runs: &Arc<AtomicUsize>,
        created: u64,
    ) -> String {
        let names = template_names(&spec, MySql::TEMPLATE_BACKEND);
        let admin = root(service).await;
        let lock = admin.lock_family(&names.family).await;
        let name = publish_under_lock(
            &admin,
            &lock,
            service.root_url(),
            &names,
            counting_build(runs),
            created,
        )
        .await;
        admin.unlock_family(lock).await;
        admin.close().await;
        name
    }

    /// Templates of other fingerprints are swept by name age and liveness only: an old one
    /// nobody holds is dropped; a young one, and an old one a live process holds in use, are kept;
    /// an unpublished one (no ready marker, any age) is dropped.
    #[tokio::test]
    async fn a_fingerprint_change_sweeps_by_name_age_and_liveness() {
        let service = mysql().await;
        let product = product();
        let runs = Arc::new(AtomicUsize::new(0));
        // Older than the threshold the sweep uses, whatever `ASTER_TEST_RESOURCE_MAX_AGE_HOURS`
        // configures.
        let old =
            unix_now() - crate::resource::reclaim_age(crate::resource::max_age()).as_secs() - 3_600;

        let abandoned =
            template_left_behind(&service, TemplateSpec::new(&product, "v1"), &runs, old).await;
        let v2 = service
            .template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(!exists(&service, &abandoned).await, "old and unused: swept");

        let held =
            template_left_behind(&service, TemplateSpec::new(&product, "v1"), &runs, old).await;
        inuse::hold(MySql::use_lock(service.root_url(), &held)).await;
        service
            .template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(
            exists(&service, &held).await,
            "old but in use by a live process: kept"
        );
        drop_named(&service, &held).await;

        let young = template_left_behind(
            &service,
            TemplateSpec::new(&product, "v1"),
            &runs,
            unix_now(),
        )
        .await;
        service
            .template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(exists(&service, &young).await, "young: kept");
        drop_named(&service, &young).await;

        // A dead build: created, never marked ready (or even given its marker table).
        let dead = template_names(&TemplateSpec::new(&product, "v3"), MySql::TEMPLATE_BACKEND)
            .published_at(unix_now());
        create_named(&service, &dead).await;
        service
            .template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(!exists(&service, &dead).await, "dead build: swept");

        assert_eq!(
            runs.load(Ordering::SeqCst),
            4,
            "three v1 builds, one v2 build reused after"
        );
        drop_named(&service, v2.name()).await;
    }

    /// Dropping a guard while the test's own transactions still hold metadata locks on the
    /// database (a current-thread runtime cannot run the test's connections meanwhile) kills those
    /// sessions instead of waiting for them: one using the database as its default, one holding
    /// a lock on it from another default database.
    #[test]
    fn drop_does_not_wait_for_the_tests_own_open_transaction() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (service, name, connections, elsewhere) = runtime.block_on(async {
            let service = mysql().await;
            let database = service.database().await;
            let elsewhere = service.database().await;
            let name = database.name().to_owned();
            let connection = database.connect().await;
            for sql in [
                "CREATE TABLE held (id BIGINT PRIMARY KEY)".to_owned(),
                "START TRANSACTION".to_owned(),
                "INSERT INTO held VALUES (1)".to_owned(),
            ] {
                connection.execute_unprepared(&sql).await.expect("held");
            }
            let other = elsewhere.connect().await;
            for sql in [
                "START TRANSACTION".to_owned(),
                format!("SELECT COUNT(*) FROM `{name}`.held"),
            ] {
                other
                    .execute_unprepared(&sql)
                    .await
                    .expect("held elsewhere");
            }
            let started = std::time::Instant::now();
            drop(database);
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "the drop did not wait out the lock: {:?}",
                started.elapsed()
            );
            (service, name, (connection, other), elsewhere)
        });
        assert!(!runtime.block_on(exists(&service, &name)), "dropped");
        drop(connections);
        runtime.block_on(elsewhere.cleanup());
    }

    /// A template with objects a table replay cannot reproduce is refused loudly, naming them.
    #[tokio::test]
    async fn a_template_with_views_triggers_or_routines_is_refused() {
        let service = mysql().await;
        let product = product();
        let names = template_names(&TemplateSpec::new(&product, "v1"), MySql::TEMPLATE_BACKEND);
        let attempt = tokio::spawn({
            let (service, product) = (service.clone(), product.clone());
            async move {
                service
                    .template(TemplateSpec::new(&product, "v1"), |db| async move {
                        for sql in [
                            "CREATE TABLE base (id BIGINT PRIMARY KEY)",
                            "CREATE VIEW base_view AS SELECT id FROM base",
                            "CREATE TRIGGER base_insert BEFORE INSERT ON base \
                             FOR EACH ROW SET NEW.id = NEW.id",
                            "CREATE FUNCTION base_count() RETURNS INT DETERMINISTIC RETURN 1",
                        ] {
                            db.execute_unprepared(sql).await.expect(sql);
                        }
                        db.close().await.expect("close");
                    })
                    .await
                    .name()
                    .to_owned()
            }
        })
        .await;
        let panic = attempt.expect_err("refused").into_panic();
        let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        for object in [
            "view base_view",
            "trigger base_insert",
            "function base_count",
        ] {
            assert!(message.contains(object), "{object}: {message}");
        }
        let root = root(&service).await;
        for name in root.databases_with_prefix(&names.family).await {
            let parsed = crate::template::parse_template_name(&names.product_prefix, &name)
                .expect("a template name");
            assert!(
                !MySql::is_published(&root, &name, &parsed).await,
                "refused before publication, so the next builder rebuilds it"
            );
            MySql::drop_database(&root, &name).await.expect("drop");
        }
        root.close().await;
    }
}
