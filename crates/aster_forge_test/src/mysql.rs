//! Shared `MySQL` service, per-test databases and immutable schema templates.
//!
//! The API matches the `postgres` module. `MySQL` has no database-level `TEMPLATE` clause, so a
//! template here is a published schema whose DDL each per-test database replays: under a
//! `GET_LOCK` the first process builds the template database, writes its ready marker last, and
//! every process reads the published DDL (`SHOW CREATE TABLE`) once and caches it in memory.
//! A clone replays the DDL with foreign-key checks off and copies the rows of every non-empty
//! template table (for example `seaql_migrations`) server-side.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement};

use crate::database::{connect_with_retry, select_one};
use crate::docker::{ProbeFuture, ServiceCache, ServiceEndpoint, ServiceSpec, unix_now};
use crate::inuse;
use crate::resource::{
    blocking_cleanup, is_stale, max_age, new_test_database_name, test_database_created_at,
};
use crate::template::{
    TemplateNames, TemplateSpec, parse_template_name, short_hash, template_names,
};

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
const LOCK_TIMEOUT_SECONDS: u32 = 600;
const DROP_TIMEOUT: Duration = Duration::from_secs(30);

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

/// Handle to the machine-wide shared `MySQL` service.
#[derive(Clone, Debug)]
pub struct MysqlService {
    root_url: String,
    user_base: String,
}

/// Ensures the shared `MySQL` container and returns its handle.
///
/// Every call ensures and health-checks the container; the first call for a container in a
/// process also ensures the
/// [`MYSQL_TEST_USER`] account, and reclaims per-test databases older than
/// [`crate::resource::max_age`].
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
            let root = connect_single(&service.root_url).await;
            for sql in [
                format!(
                    "CREATE USER IF NOT EXISTS '{MYSQL_TEST_USER}'@'%' \
                     IDENTIFIED BY '{MYSQL_TEST_PASSWORD}'"
                ),
                format!("GRANT ALL PRIVILEGES ON *.* TO '{MYSQL_TEST_USER}'@'%'"),
            ] {
                execute(&root, &sql).await;
            }
            close(root).await;
            service.reclaim_test_databases(max_age()).await;
            service
        })
        .await
}

/// Isolated per-test `MySQL` database, dropped with the guard (see
/// `postgres::PostgresDatabase` for the cleanup contract).
#[derive(Debug)]
pub struct MysqlDatabase {
    name: String,
    url: String,
    root_url: String,
    armed: bool,
}

/// A published, immutable schema template and its cached DDL.
#[derive(Clone, Debug)]
pub struct MysqlTemplate {
    name: String,
    snapshot: Arc<Snapshot>,
}

#[derive(Debug)]
struct Snapshot {
    create_tables: Vec<String>,
    /// Non-empty tables with their stored (non-generated) columns, in table order.
    tables_with_rows: Vec<(String, Vec<String>)>,
}

impl MysqlTemplate {
    /// Template database name, `<product>_tpl_<fingerprint>`.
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
        let database = self.guard(new_test_database_name());
        let root = connect_single(&self.root_url).await;
        execute(
            &root,
            &format!("CREATE DATABASE {}", quote_identifier(&database.name)),
        )
        .await;
        close(root).await;
        database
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
        let connection = connect_single(&mysql_url(&self.root_url, &database.name)).await;
        execute(&connection, "SET FOREIGN_KEY_CHECKS = 0").await;
        // DDL replays with the server's session defaults, the same ones the template build used
        // (including `innodb_ft_enable_stopword`, which FULLTEXT indexes capture at creation).
        for create_table in &template.snapshot.create_tables {
            execute(&connection, create_table).await;
        }
        if !template.snapshot.tables_with_rows.is_empty() {
            // A seeded 0 in an AUTO_INCREMENT column is copied as 0, not renumbered.
            execute(
                &connection,
                "SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',NO_AUTO_VALUE_ON_ZERO')",
            )
            .await;
            for (table, columns) in &template.snapshot.tables_with_rows {
                // An explicit column list: generated columns are computed by the target, and
                // invisible columns are not part of `SELECT *`.
                let columns = columns
                    .iter()
                    .map(|column| quote_identifier(column))
                    .collect::<Vec<_>>()
                    .join(", ");
                execute(
                    &connection,
                    &format!(
                        "INSERT INTO {} ({columns}) SELECT {columns} FROM {}.{}",
                        quote_identifier(table),
                        quote_identifier(&template.name),
                        quote_identifier(table)
                    ),
                )
                .await;
            }
        }
        execute(&connection, "SET FOREIGN_KEY_CHECKS = 1").await;
        close(connection).await;
        database
    }

    /// Returns the published template for `spec`, building it first if no process has.
    ///
    /// The builder holds the family's `GET_LOCK` on a dedicated connection (released by the
    /// server if the builder dies), creates `<product>_tpl_<fingerprint>_<now>` with an unready
    /// marker row, runs `build` against it, and marks it ready last. Under the lock, databases of
    /// the family without the ready marker belong to a dead builder and are dropped. The DDL of a
    /// published template is read once per process and cached by its name (a rebuild gets a new
    /// name).
    ///
    /// Before releasing the family lock, this process takes the template's "in use" lock for the
    /// rest of its life. Afterwards, templates of the same product with another fingerprint are
    /// swept: unpublished ones always, published ones once their name is older than
    /// [`crate::resource::max_age`] and no process holds them in use, each while holding its
    /// family lock.
    ///
    /// # Panics
    ///
    /// Panics for an invalid spec, failed statements, or a panicking `build`.
    pub async fn template<F, Fut>(&self, spec: TemplateSpec<'_>, build: F) -> MysqlTemplate
    where
        F: FnOnce(DatabaseConnection) -> Fut,
        Fut: Future<Output = ()>,
    {
        static SNAPSHOTS: Mutex<Option<HashMap<String, Arc<Snapshot>>>> = Mutex::new(None);
        let names = template_names(&spec, "mysql");
        let lock = connect_single(&self.root_url).await;
        let family_lock = build_lock_name(&names.family);
        acquire_lock(&lock, &family_lock, LOCK_TIMEOUT_SECONDS).await;
        let name = self
            .ensure_published(&lock, &names, build, unix_now())
            .await;
        let cached = SNAPSHOTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|snapshots| snapshots.get(&name).cloned());
        let snapshot = if let Some(snapshot) = cached {
            snapshot
        } else {
            let snapshot = Arc::new(read_snapshot(&lock, &name).await);
            SNAPSHOTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(HashMap::new)
                .insert(name.clone(), Arc::clone(&snapshot));
            snapshot
        };
        inuse::hold(
            &self.root_url,
            format!("SELECT GET_LOCK('{}', 0)", use_lock_name(&name)),
        )
        .await;
        release_lock(&lock, &family_lock).await;
        close(lock).await;
        self.sweep_stale_templates(&names.product_prefix, &names.family, max_age())
            .await;
        MysqlTemplate { name, snapshot }
    }

    /// With the family lock held: drops dead builds, returns the published template, building it
    /// (created at `now`) when there is none.
    async fn ensure_published<F, Fut>(
        &self,
        lock: &DatabaseConnection,
        names: &TemplateNames,
        build: F,
        now: u64,
    ) -> String
    where
        F: FnOnce(DatabaseConnection) -> Fut,
        Fut: Future<Output = ()>,
    {
        let locked_by = session_id(lock).await;
        let mut published = None;
        for name in database_names(lock, &format!("{}%", like_escape(&names.product_prefix))).await
        {
            let Some(parsed) = parse_template_name(&names.product_prefix, &name) else {
                continue;
            };
            if parsed.family != names.family {
                continue;
            }
            if is_published(lock, &name).await {
                if published
                    .as_ref()
                    .is_none_or(|(created, _)| parsed.created > *created)
                {
                    published = Some((parsed.created, name));
                }
            } else {
                drop_database_now(lock, &name).await;
            }
        }
        if let Some((_, name)) = published {
            return name;
        }
        crate::pause::point(&format!("template.build_locked:{}", names.family)).await;
        let name = names.published_at(now);
        let quoted = quote_identifier(&name);
        execute(lock, &format!("CREATE DATABASE {quoted}")).await;
        execute(
            lock,
            &format!("CREATE TABLE {quoted}.{READY_TABLE} (ready TINYINT NOT NULL)"),
        )
        .await;
        execute(
            lock,
            &format!("INSERT INTO {quoted}.{READY_TABLE} VALUES (0)"),
        )
        .await;
        let connection = connect_with_retry(&mysql_url(&self.root_url, &name), "MySQL").await;
        build(connection.clone()).await;
        connection
            .close()
            .await
            .expect("template build connection should close");
        crate::pause::point(&format!("template.before_publish:{}", names.family)).await;
        assert_same_session(lock, locked_by).await;
        execute(
            lock,
            &format!("UPDATE {quoted}.{READY_TABLE} SET ready = 1"),
        )
        .await;
        name
    }

    /// Drops per-test databases (Forge names only) older than `max_age`; see
    /// `postgres::PostgresService::reclaim_test_databases`.
    ///
    /// # Panics
    ///
    /// Panics when the catalog query or a drop fails.
    pub async fn reclaim_test_databases(&self, max_age: Duration) -> Vec<String> {
        let root = connect_single(&self.root_url).await;
        let now = unix_now();
        let mut dropped = Vec::new();
        for name in database_names(&root, "forge\\_t\\_%").await {
            if test_database_created_at(&name)
                .is_some_and(|created| is_stale(created, now, max_age))
            {
                execute(
                    &root,
                    &format!("DROP DATABASE IF EXISTS {}", quote_identifier(&name)),
                )
                .await;
                dropped.push(name);
            }
        }
        close(root).await;
        dropped
    }

    /// Sweeps templates of the product other than the `keep` family, deciding from the name and
    /// server locks only: under the template's family lock, an unpublished database belongs to a
    /// dead builder; a published one is dropped when its name is older than `max_age` and no
    /// process holds its "in use" lock.
    async fn sweep_stale_templates(&self, product_prefix: &str, keep: &str, max_age: Duration) {
        let root = connect_single(&self.root_url).await;
        let now = unix_now();
        for name in database_names(&root, &format!("{}%", like_escape(product_prefix))).await {
            let Some(parsed) = parse_template_name(product_prefix, &name) else {
                continue;
            };
            if parsed.family == keep {
                continue;
            }
            let family_lock = build_lock_name(&parsed.family);
            if !try_lock(&root, &family_lock).await {
                continue;
            }
            let reclaim = !is_published(&root, &name).await
                || (is_stale(parsed.created, now, max_age) && !in_use(&root, &name).await);
            if reclaim {
                drop_database_now(&root, &name).await;
                tracing::info!(template = %name, "dropped stale test template");
            }
            release_lock(&root, &family_lock).await;
        }
        close(root).await;
    }

    fn guard(&self, name: String) -> MysqlDatabase {
        MysqlDatabase {
            url: self.database_url(&name),
            root_url: self.root_url.clone(),
            name,
            armed: true,
        }
    }
}

impl MysqlDatabase {
    /// Database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Connection URL for [`MYSQL_TEST_USER`].
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Connects, retrying while the server becomes ready.
    ///
    /// # Panics
    ///
    /// Panics when no connection succeeds before the readiness timeout.
    pub async fn connect(&self) -> DatabaseConnection {
        connect_with_retry(&self.url, "MySQL").await
    }

    /// Drops the database now.
    ///
    /// # Panics
    ///
    /// Panics when the root connection or the drop fails.
    pub async fn cleanup(mut self) {
        // Disarm only after the drop succeeded: cancelled or failed, `Drop` still drops it.
        drop_database(&self.root_url, &self.name)
            .await
            .unwrap_or_else(|error| panic!("failed to drop test database {}: {error}", self.name));
        self.armed = false;
    }
}

impl Drop for MysqlDatabase {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let root_url = self.root_url.clone();
        let name = self.name.clone();
        blocking_cleanup(
            &format!("MySQL test database {name}"),
            DROP_TIMEOUT,
            async move { drop_database(&root_url, &name).await },
        );
    }
}

async fn drop_database(root_url: &str, name: &str) -> Result<(), String> {
    let mut options = ConnectOptions::new(root_url);
    options.max_connections(1).sqlx_logging(false);
    let root = Database::connect(options)
        .await
        .map_err(|error| error.to_string())?;
    let result = root
        .execute_unprepared(&format!(
            "DROP DATABASE IF EXISTS {}",
            quote_identifier(name)
        ))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let closed = root.close().await.map_err(|error| error.to_string());
    result.and(closed)
}

async fn is_published(connection: &DatabaseConnection, name: &str) -> bool {
    let marker = connection
        .query_one_raw(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::MySql,
            "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_schema = ? AND table_name = ?",
            [name.into(), READY_TABLE.into()],
        ))
        .await
        .unwrap_or_else(|error| panic!("MySQL catalog query failed: {error}"))
        .and_then(|row| row.try_get_by_index::<i64>(0).ok())
        .unwrap_or(0);
    if marker == 0 {
        return false;
    }
    connection
        .query_one_raw(Statement::from_string(
            sea_orm::DatabaseBackend::MySql,
            format!(
                "SELECT ready FROM {}.{READY_TABLE} WHERE ready = 1 LIMIT 1",
                quote_identifier(name)
            ),
        ))
        .await
        .unwrap_or_else(|error| panic!("MySQL template marker query failed: {error}"))
        .is_some()
}

async fn read_snapshot(connection: &DatabaseConnection, name: &str) -> Snapshot {
    let quoted = quote_identifier(name);
    let tables: Vec<String> = connection
        .query_all_raw(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::MySql,
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = ? AND table_type = 'BASE TABLE' AND table_name <> ? \
             ORDER BY table_name",
            [name.into(), READY_TABLE.into()],
        ))
        .await
        .unwrap_or_else(|error| panic!("MySQL template table query failed: {error}"))
        .iter()
        .filter_map(|row| row.try_get_by_index::<String>(0).ok())
        .collect();
    let mut snapshot = Snapshot {
        create_tables: Vec::with_capacity(tables.len()),
        tables_with_rows: Vec::new(),
    };
    for table in tables {
        let row = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::MySql,
                format!("SHOW CREATE TABLE {quoted}.{}", quote_identifier(&table)),
            ))
            .await
            .unwrap_or_else(|error| panic!("SHOW CREATE TABLE {table} failed: {error}"))
            .unwrap_or_else(|| panic!("SHOW CREATE TABLE {table} returned no row"));
        snapshot.create_tables.push(
            row.try_get_by_index::<String>(1)
                .unwrap_or_else(|error| panic!("SHOW CREATE TABLE {table}: {error}")),
        );
        let has_rows = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::MySql,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM {quoted}.{})",
                    quote_identifier(&table)
                ),
            ))
            .await
            .unwrap_or_else(|error| panic!("row check of {table} failed: {error}"))
            .and_then(|row| row.try_get_by_index::<i64>(0).ok())
            .unwrap_or(0);
        if has_rows != 0 {
            let columns = connection
                .query_all_raw(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::MySql,
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_schema = ? AND table_name = ? \
                     AND extra NOT LIKE '%STORED GENERATED%' \
                     AND extra NOT LIKE '%VIRTUAL GENERATED%' ORDER BY ordinal_position",
                    [name.into(), table.clone().into()],
                ))
                .await
                .unwrap_or_else(|error| panic!("column query of {table} failed: {error}"))
                .iter()
                .filter_map(|row| row.try_get_by_index::<String>(0).ok())
                .collect();
            snapshot.tables_with_rows.push((table, columns));
        }
    }
    snapshot
}

async fn acquire_lock(connection: &DatabaseConnection, lock: &str, timeout: u32) {
    let acquired = scalar_i64(connection, &format!("SELECT GET_LOCK('{lock}', {timeout})")).await;
    assert_eq!(
        acquired, 1,
        "timed out waiting for the template lock {lock}"
    );
}

async fn try_lock(connection: &DatabaseConnection, lock: &str) -> bool {
    scalar_i64(connection, &format!("SELECT GET_LOCK('{lock}', 0)")).await == 1
}

async fn release_lock(connection: &DatabaseConnection, lock: &str) {
    execute(connection, &format!("SELECT RELEASE_LOCK('{lock}')")).await;
}

/// `GET_LOCK` name of a template family's build lock (`ftb_<16 hex>`).
fn build_lock_name(family: &str) -> String {
    format!("ftb_{}", short_hash(family))
}

/// This process's "in use" lock name for a template (`ftu_<16 hex>_<12 hex>`, unique per process).
fn use_lock_name(template: &str) -> String {
    static PROCESS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let process =
        PROCESS.get_or_init(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_owned());
    format!("ftu_{}_{process}", short_hash(template))
}

/// Whether any live process holds an "in use" lock on `template`.
async fn in_use(connection: &DatabaseConnection, template: &str) -> bool {
    scalar_i64(
        connection,
        &format!(
            "SELECT COUNT(*) FROM performance_schema.metadata_locks \
             WHERE object_type = 'USER LEVEL LOCK' AND lock_status = 'GRANTED' \
             AND object_name LIKE 'ftu\\_{}\\_%'",
            short_hash(template)
        ),
    )
    .await
        > 0
}

async fn drop_database_now(connection: &DatabaseConnection, name: &str) {
    execute(
        connection,
        &format!("DROP DATABASE IF EXISTS {}", quote_identifier(name)),
    )
    .await;
}

/// Escapes `LIKE` wildcards in a literal prefix.
fn like_escape(literal: &str) -> String {
    literal
        .replace('\\', "\\\\")
        .replace('_', "\\_")
        .replace('%', "\\%")
}

async fn scalar_i64(connection: &DatabaseConnection, sql: &str) -> i64 {
    connection
        .query_one_raw(Statement::from_string(sea_orm::DatabaseBackend::MySql, sql))
        .await
        .unwrap_or_else(|error| panic!("MySQL test query failed ({sql}): {error}"))
        .and_then(|row| row.try_get_by_index::<i64>(0).ok())
        .unwrap_or(0)
}

async fn database_names(connection: &DatabaseConnection, like: &str) -> Vec<String> {
    connection
        .query_all_raw(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::MySql,
            "SELECT schema_name FROM information_schema.schemata WHERE schema_name LIKE ?",
            [like.into()],
        ))
        .await
        .unwrap_or_else(|error| panic!("MySQL catalog query failed: {error}"))
        .iter()
        .filter_map(|row| row.try_get_by_index::<String>(0).ok())
        .collect()
}

async fn connect_single(url: &str) -> DatabaseConnection {
    // One physical session that the pool never recycles: session-level locks (the template
    // build lock) live exactly as long as this connection.
    let mut options = ConnectOptions::new(url);
    options
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .test_before_acquire(false)
        .sqlx_logging(false);
    let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
    loop {
        match Database::connect(options.clone()).await {
            Ok(connection) => return connection,
            Err(error) if tokio::time::Instant::now() >= deadline => {
                panic!("MySQL test server did not accept a connection: {error}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

async fn execute(connection: &DatabaseConnection, sql: &str) {
    connection
        .execute_unprepared(sql)
        .await
        .unwrap_or_else(|error| panic!("MySQL test statement failed ({sql}): {error}"));
}

async fn close(connection: DatabaseConnection) {
    connection
        .close()
        .await
        .unwrap_or_else(|error| panic!("failed to close MySQL admin connection: {error}"));
}

fn mysql_url(root_url: &str, database: &str) -> String {
    root_url.rsplit_once('/').map_or_else(
        || root_url.to_owned(),
        |(base, _)| format!("{base}/{database}"),
    )
}

fn quote_identifier(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

/// Identity of the server session behind a single-connection pool.
async fn session_id(connection: &DatabaseConnection) -> i64 {
    connection
        .query_one_raw(Statement::from_string(
            connection.get_database_backend(),
            "SELECT CAST(CONNECTION_ID() AS SIGNED)",
        ))
        .await
        .unwrap_or_else(|error| panic!("session identity query failed: {error}"))
        .and_then(|row| row.try_get_by_index::<i64>(0).ok())
        .unwrap_or_default()
}

/// Refuses to publish when the build lock's session was replaced during the build: the lock
/// died with it, so another builder may already own the family.
async fn assert_same_session(connection: &DatabaseConnection, locked_by: i64) {
    assert_eq!(
        session_id(connection).await,
        locked_by,
        "the template build lock's session was lost during the build; not publishing"
    );
}

/// Real-Docker contract tests against the shared `MySQL` service (run in CI).
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::pause::Pause;
    use crate::wait::wait_until;

    fn product() -> String {
        format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
    }

    async fn exists(service: &MysqlService, name: &str) -> bool {
        let root = connect_single(service.root_url()).await;
        let found = !database_names(&root, name).await.is_empty();
        close(root).await;
        found
    }

    async fn drop_named(service: &MysqlService, name: &str) {
        drop_database(service.root_url(), name).await.expect("drop");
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
        let root = connect_single(service.root_url()).await;
        for name in [&old, &fresh, &foreign] {
            execute(
                &root,
                &format!("CREATE DATABASE {}", quote_identifier(name)),
            )
            .await;
        }
        close(root).await;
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
                let connection = connect_single(&mysql_url(&root_url, &database)).await;
                let count = scalar_i64(
                    &connection,
                    "SELECT COUNT(*) FROM notes WHERE MATCH(body) AGAINST ('the')",
                )
                .await;
                close(connection).await;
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
        connection.close().await.expect("close");
        clone.cleanup().await;
        drop_named(&service, template.name()).await;
    }

    async fn waiting_on_lock(service: &MysqlService, family: &str) -> bool {
        let root = connect_single(service.root_url()).await;
        let waiting = scalar_i64(
            &root,
            &format!(
                "SELECT COUNT(*) FROM performance_schema.metadata_locks \
                 WHERE object_type = 'USER LEVEL LOCK' AND object_name = '{}' \
                 AND lock_status = 'PENDING'",
                build_lock_name(family)
            ),
        )
        .await;
        close(root).await;
        waiting > 0
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_builders_build_one_template() {
        let service = mysql().await;
        let product = product();
        let names = template_names(&TemplateSpec::new(&product, "v1"), "mysql");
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
        let names = template_names(&TemplateSpec::new(&product, "v1"), "mysql");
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
        let names = template_names(&spec, "mysql");
        let lock = connect_single(service.root_url()).await;
        let family_lock = build_lock_name(&names.family);
        acquire_lock(&lock, &family_lock, 30).await;
        let name = service
            .ensure_published(&lock, &names, counting_build(runs), created)
            .await;
        release_lock(&lock, &family_lock).await;
        close(lock).await;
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
        let old = unix_now() - 7 * 3_600;

        let abandoned =
            template_left_behind(&service, TemplateSpec::new(&product, "v1"), &runs, old).await;
        let v2 = service
            .template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(!exists(&service, &abandoned).await, "old and unused: swept");

        let held =
            template_left_behind(&service, TemplateSpec::new(&product, "v1"), &runs, old).await;
        inuse::hold(
            service.root_url(),
            format!("SELECT GET_LOCK('{}', 0)", use_lock_name(&held)),
        )
        .await;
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
        let dead =
            template_names(&TemplateSpec::new(&product, "v3"), "mysql").published_at(unix_now());
        let root = connect_single(service.root_url()).await;
        execute(
            &root,
            &format!("CREATE DATABASE {}", quote_identifier(&dead)),
        )
        .await;
        close(root).await;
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
}
