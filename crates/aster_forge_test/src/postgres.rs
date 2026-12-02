//! Shared `PostgreSQL` service, per-test databases and immutable schema templates.
//!
//! ```ignore
//! let pg = aster_forge_test::postgres::postgres().await;
//! let template = pg
//!     .template(TemplateSpec::new("asterdrive", env!("ASTER_TEST_SCHEMA_FINGERPRINT")), |db| async move {
//!         run_product_migrations::<Migrator>(&db, &lock_options).await.expect("migrate template");
//!     })
//!     .await;
//! let database = pg.database_from(&template).await; // dropped with the guard
//! let connection = database.connect().await;
//! ```
//!
//! The service container is shared by every process on the machine (see [`crate::docker`]).
//! A per-test database belongs to its [`PostgresDatabase`] guard; leftovers of crashed or killed
//! tests are reclaimed by age when a process first connects to the service. Templates are built
//! once per fingerprint under a server-side advisory lock, published atomically by renaming the
//! finished database, and never modified afterwards.

use std::future::Future;
use std::time::Duration;

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement};

use crate::database::{connect_with_retry, select_one};
use crate::docker::{Fnv64, ProbeFuture, ServiceCache, ServiceEndpoint, ServiceSpec, unix_now};
use crate::inuse;
use crate::resource::{
    blocking_cleanup, is_stale, max_age, new_test_database_name, test_database_created_at,
};
use crate::template::{TemplateNames, TemplateSpec, parse_template_name, template_names};

const POSTGRES_PORT: u16 = 5432;
const DROP_TIMEOUT: Duration = Duration::from_secs(30);

/// Container configuration of the shared `PostgreSQL` service. Server settings that tests rely
/// on are part of its fingerprint: durability is off (test data is disposable), parallel query
/// workers are off (they made per-test timings erratic), and connections are raised for
/// process-per-test runners.
#[must_use]
pub fn service_spec() -> ServiceSpec {
    let settings = [
        "fsync=off",
        "synchronous_commit=off",
        "full_page_writes=off",
        "max_connections=500",
        "max_parallel_workers_per_gather=0",
        "max_parallel_maintenance_workers=0",
    ];
    let mut cmd = vec!["postgres".to_owned()];
    for setting in settings {
        cmd.push("-c".to_owned());
        cmd.push(setting.to_owned());
    }
    ServiceSpec {
        service: "postgres",
        image: "postgres",
        tag: "16",
        cmd,
        env: vec![
            "POSTGRES_USER=postgres".to_owned(),
            "POSTGRES_PASSWORD=postgres".to_owned(),
            "POSTGRES_DB=postgres".to_owned(),
        ],
        ports: vec![POSTGRES_PORT],
        shm_size: Some(1024 * 1024 * 1024),
        probe,
    }
}

fn probe(endpoint: ServiceEndpoint) -> ProbeFuture {
    Box::pin(async move { select_one(&admin_url(endpoint.port(POSTGRES_PORT))).await })
}

fn admin_url(port: u16) -> String {
    format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres")
}

/// Handle to the machine-wide shared `PostgreSQL` service.
#[derive(Clone, Debug)]
pub struct PostgresService {
    admin_url: String,
}

/// Ensures the shared `PostgreSQL` container and returns its handle.
///
/// Every call ensures and health-checks the container. The first call for a container in a
/// process also reclaims per-test databases older than [`crate::resource::max_age`]; later calls
/// return the cached handle while the container is unchanged.
///
/// # Panics
///
/// Panics when Docker or the service is unusable (see [`crate::docker::ensure_service`]).
pub async fn postgres() -> PostgresService {
    static SERVICE: ServiceCache<PostgresService> = ServiceCache::new();
    SERVICE
        .get(&service_spec(), |endpoint| async move {
            let service = PostgresService {
                admin_url: admin_url(endpoint.port(POSTGRES_PORT)),
            };
            service.reclaim_test_databases(max_age()).await;
            service
        })
        .await
}

/// Isolated per-test `PostgreSQL` database, dropped with the guard.
///
/// [`Self::cleanup`] is the primary path and reports failures. Dropping the guard without it
/// (including during a panic or a cancelled test) drops the database on a separate thread, with a
/// timeout, logging failures through `tracing` instead of panicking.
#[derive(Debug)]
pub struct PostgresDatabase {
    name: String,
    url: String,
    admin_url: String,
    armed: bool,
}

/// A published, immutable schema template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostgresTemplate {
    name: String,
}

impl PostgresTemplate {
    /// Template database name, `<product>_tpl_<fingerprint>`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl PostgresService {
    /// Admin URL of the `postgres` maintenance database (user `postgres`).
    #[must_use]
    pub fn admin_url(&self) -> &str {
        &self.admin_url
    }

    /// URL of database `name` on this server.
    #[must_use]
    pub fn database_url(&self, name: &str) -> String {
        database_url(&self.admin_url, name)
    }

    /// Creates an empty per-test database.
    ///
    /// # Panics
    ///
    /// Panics when the admin connection or `CREATE DATABASE` fails.
    pub async fn database(&self) -> PostgresDatabase {
        let database = self.guard(new_test_database_name());
        let admin = connect_single(&self.admin_url).await;
        execute(
            &admin,
            &format!("CREATE DATABASE {}", quote_identifier(&database.name)),
        )
        .await;
        close(admin).await;
        database
    }

    /// Creates a per-test database cloned from a published template.
    ///
    /// The template cannot be swept meanwhile: this process holds its "in use" lock from
    /// [`Self::template`] until it exits. Concurrent clones do not block each other.
    ///
    /// # Panics
    ///
    /// Panics when the admin connection or `CREATE DATABASE ... TEMPLATE` fails.
    pub async fn database_from(&self, template: &PostgresTemplate) -> PostgresDatabase {
        let database = self.guard(new_test_database_name());
        let admin = connect_single(&self.admin_url).await;
        execute(
            &admin,
            &format!(
                "CREATE DATABASE {} TEMPLATE {}",
                quote_identifier(&database.name),
                quote_identifier(&template.name)
            ),
        )
        .await;
        close(admin).await;
        database
    }

    /// Returns the published template for `spec`, building it first if no process has.
    ///
    /// Building happens at most once per fingerprint on the server: the builder holds the
    /// family's `pg_advisory_lock` on a dedicated connection (released by the server if the builder
    /// dies), creates `<product>_tpb_<fingerprint>_<now>`, hands a connection to `build`
    /// (typically `run_product_migrations`), and publishes by renaming it to
    /// `<product>_tpl_<fingerprint>_<now>` with connections disallowed. Other callers wait on the
    /// lock and then use the published template. Under the lock, builds of the family that are not
    /// published belong to a dead builder and are dropped. `build` must close every connection it
    /// opens.
    ///
    /// Before releasing the family lock, this process takes the template's "in use" lock for the
    /// rest of its life, so no sweep drops a template a live process uses. Afterwards, templates of
    /// the same product with another fingerprint are swept: dead builds always, published
    /// templates once their name is older than [`crate::resource::max_age`] and no process holds
    /// them in use, each while holding its family lock.
    ///
    /// # Panics
    ///
    /// Panics for an invalid spec, failed database operations, or a panicking `build`.
    pub async fn template<F, Fut>(&self, spec: TemplateSpec<'_>, build: F) -> PostgresTemplate
    where
        F: FnOnce(DatabaseConnection) -> Fut,
        Fut: Future<Output = ()>,
    {
        let names = template_names(&spec, "postgres");
        let lock = connect_single(&self.admin_url).await;
        let family_key = advisory_key(&format!("build:{}", names.family));
        execute(&lock, &format!("SELECT pg_advisory_lock({family_key})")).await;
        let name = self
            .ensure_published(&lock, &names, build, unix_now())
            .await;
        inuse::hold(
            &self.admin_url,
            format!(
                "SELECT pg_advisory_lock_shared({})",
                advisory_key(&format!("use:{name}"))
            ),
        )
        .await;
        execute(&lock, &format!("SELECT pg_advisory_unlock({family_key})")).await;
        close(lock).await;
        self.sweep_stale_templates(&names.product_prefix, &names.family, max_age())
            .await;
        PostgresTemplate { name }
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
            match parse_template_name(&names.product_prefix, &name) {
                Some(parsed) if parsed.family == names.family && parsed.building => {
                    drop_database_now(lock, &name).await;
                }
                Some(parsed)
                    if parsed.family == names.family
                        && published
                            .as_ref()
                            .is_none_or(|(created, _)| parsed.created > *created) =>
                {
                    published = Some((parsed.created, name));
                }
                _ => {}
            }
        }
        if let Some((_, name)) = published {
            return name;
        }
        crate::pause::point(&format!("template.build_locked:{}", names.family)).await;
        let building = names.building_at(now);
        let published = names.published_at(now);
        execute(
            lock,
            &format!("CREATE DATABASE {}", quote_identifier(&building)),
        )
        .await;
        let connection =
            connect_with_retry(&database_url(&self.admin_url, &building), "PostgreSQL").await;
        build(connection.clone()).await;
        connection
            .close()
            .await
            .expect("template build connection should close");
        crate::pause::point(&format!("template.before_publish:{}", names.family)).await;
        assert_same_session(lock, locked_by).await;
        execute(
            lock,
            &format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = '{building}' AND pid <> pg_backend_pid()"
            ),
        )
        .await;
        execute(
            lock,
            &format!(
                "ALTER DATABASE {} WITH ALLOW_CONNECTIONS false",
                quote_identifier(&building)
            ),
        )
        .await;
        execute(
            lock,
            &format!(
                "ALTER DATABASE {} RENAME TO {}",
                quote_identifier(&building),
                quote_identifier(&published)
            ),
        )
        .await;
        published
    }

    /// Drops per-test databases (Forge `forge_t_<time>_<random>` names only) older than
    /// `max_age`. Runs automatically on the first [`postgres`] call of a process; exposed for
    /// explicit cleanup. Returns the dropped names.
    ///
    /// # Panics
    ///
    /// Panics when the catalog query or a drop fails.
    pub async fn reclaim_test_databases(&self, max_age: Duration) -> Vec<String> {
        let admin = connect_single(&self.admin_url).await;
        let now = unix_now();
        let mut dropped = Vec::new();
        for name in database_names(&admin, "forge\\_t\\_%").await {
            if test_database_created_at(&name)
                .is_some_and(|created| is_stale(created, now, max_age))
            {
                execute(
                    &admin,
                    &format!(
                        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                        quote_identifier(&name)
                    ),
                )
                .await;
                dropped.push(name);
            }
        }
        close(admin).await;
        dropped
    }

    /// Sweeps templates of the product other than the `keep` family, deciding from the name and
    /// server locks only (no metadata written after creation): a build (`_tpb_`) whose family lock
    /// is free belongs to a dead builder; a published template is dropped when its name is older
    /// than `max_age` and no process holds its "in use" lock. Each drop happens while holding the
    /// template's family lock.
    async fn sweep_stale_templates(&self, product_prefix: &str, keep: &str, max_age: Duration) {
        let admin = connect_single(&self.admin_url).await;
        let now = unix_now();
        for name in database_names(&admin, &format!("{}%", like_escape(product_prefix))).await {
            let Some(parsed) = parse_template_name(product_prefix, &name) else {
                continue;
            };
            if parsed.family == keep || !(parsed.building || is_stale(parsed.created, now, max_age))
            {
                continue;
            }
            let family_key = advisory_key(&format!("build:{}", parsed.family));
            if !scalar_bool(
                &admin,
                &format!("SELECT pg_try_advisory_lock({family_key})"),
            )
            .await
            {
                continue;
            }
            let use_key = advisory_key(&format!("use:{name}"));
            let unused = parsed.building
                || scalar_bool(&admin, &format!("SELECT pg_try_advisory_lock({use_key})")).await;
            if unused {
                drop_database_now(&admin, &name).await;
                tracing::info!(template = %name, "dropped stale test template");
                if !parsed.building {
                    execute(&admin, &format!("SELECT pg_advisory_unlock({use_key})")).await;
                }
            }
            execute(&admin, &format!("SELECT pg_advisory_unlock({family_key})")).await;
        }
        close(admin).await;
    }

    fn guard(&self, name: String) -> PostgresDatabase {
        PostgresDatabase {
            url: database_url(&self.admin_url, &name),
            admin_url: self.admin_url.clone(),
            name,
            armed: true,
        }
    }
}

impl PostgresDatabase {
    /// Database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Connection URL (user `postgres`).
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
        connect_with_retry(&self.url, "PostgreSQL").await
    }

    /// Drops the database now, terminating remaining connections.
    ///
    /// # Panics
    ///
    /// Panics when the admin connection or the drop fails.
    pub async fn cleanup(mut self) {
        // Disarm only after the drop succeeded: cancelled or failed, the guard's `Drop` still
        // drops the database.
        drop_database(&self.admin_url, &self.name)
            .await
            .unwrap_or_else(|error| panic!("failed to drop test database {}: {error}", self.name));
        self.armed = false;
    }
}

impl Drop for PostgresDatabase {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let admin_url = self.admin_url.clone();
        let name = self.name.clone();
        blocking_cleanup(
            &format!("PostgreSQL test database {name}"),
            DROP_TIMEOUT,
            async move { drop_database(&admin_url, &name).await },
        );
    }
}

async fn drop_database(admin_url: &str, name: &str) -> Result<(), String> {
    let mut options = ConnectOptions::new(admin_url);
    options.max_connections(1).sqlx_logging(false);
    let admin = Database::connect(options)
        .await
        .map_err(|error| error.to_string())?;
    let result = admin
        .execute_unprepared(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(name)
        ))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    let closed = admin.close().await.map_err(|error| error.to_string());
    result.and(closed)
}

async fn drop_database_now(connection: &DatabaseConnection, name: &str) {
    execute(
        connection,
        &format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(name)
        ),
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
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    loop {
        match Database::connect(options.clone()).await {
            Ok(connection) => return connection,
            Err(error) if tokio::time::Instant::now() >= deadline => {
                panic!("PostgreSQL test server did not accept a connection: {error}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

async fn execute(connection: &DatabaseConnection, sql: &str) {
    connection
        .execute_unprepared(sql)
        .await
        .unwrap_or_else(|error| panic!("PostgreSQL test statement failed ({sql}): {error}"));
}

async fn close(connection: DatabaseConnection) {
    connection
        .close()
        .await
        .unwrap_or_else(|error| panic!("failed to close PostgreSQL admin connection: {error}"));
}

async fn scalar_bool(connection: &DatabaseConnection, sql: &str) -> bool {
    connection
        .query_one_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            sql,
        ))
        .await
        .unwrap_or_else(|error| panic!("PostgreSQL test query failed ({sql}): {error}"))
        .and_then(|row| row.try_get_by_index::<bool>(0).ok())
        .unwrap_or(false)
}

#[cfg(test)]
async fn database_exists(connection: &DatabaseConnection, name: &str) -> bool {
    connection
        .query_one_raw(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM pg_database WHERE datname = $1",
            [name.into()],
        ))
        .await
        .unwrap_or_else(|error| panic!("PostgreSQL catalog query failed: {error}"))
        .is_some()
}

async fn database_names(connection: &DatabaseConnection, like: &str) -> Vec<String> {
    connection
        .query_all_raw(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT datname::text FROM pg_database WHERE datname LIKE $1",
            [like.into()],
        ))
        .await
        .unwrap_or_else(|error| panic!("PostgreSQL catalog query failed: {error}"))
        .iter()
        .filter_map(|row| row.try_get_by_index::<String>(0).ok())
        .collect()
}

/// Advisory-lock key: a stable 63-bit hash of a lock name.
fn advisory_key(published: &str) -> i64 {
    let mut hash = Fnv64::new();
    hash.write("forge-test-template-lock");
    hash.write(published);
    i64::try_from(hash.finish() >> 1).unwrap_or(i64::MAX)
}

fn database_url(admin_url: &str, name: &str) -> String {
    admin_url.rsplit_once('/').map_or_else(
        || admin_url.to_owned(),
        |(base, _)| format!("{base}/{name}"),
    )
}

fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Identity of the server session behind a single-connection pool.
async fn session_id(connection: &DatabaseConnection) -> i64 {
    connection
        .query_one_raw(Statement::from_string(
            connection.get_database_backend(),
            "SELECT CAST(pg_backend_pid() AS BIGINT)",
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

/// Real-Docker contract tests against the shared `PostgreSQL` service. Each test uses its own
/// template product name, so tests never share a template.
#[cfg(test)]
mod tests {
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;
    use crate::pause::Pause;
    use crate::wait::wait_until;

    const CHILD_ENV: &str = "ASTER_FORGE_TEST_CHILD_TEMPLATE";

    fn product() -> String {
        format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
    }

    async fn exists(pg: &PostgresService, name: &str) -> bool {
        let admin = connect_single(pg.admin_url()).await;
        let found = database_exists(&admin, name).await;
        close(admin).await;
        found
    }

    async fn create_named(pg: &PostgresService, name: &str) {
        let admin = connect_single(pg.admin_url()).await;
        execute(
            &admin,
            &format!("CREATE DATABASE {}", quote_identifier(name)),
        )
        .await;
        close(admin).await;
    }

    async fn names_like(pg: &PostgresService, prefix: &str) -> Vec<String> {
        let admin = connect_single(pg.admin_url()).await;
        let names = database_names(&admin, &format!("{}%", like_escape(prefix))).await;
        close(admin).await;
        names
    }

    const TAIL_LINES: usize = 40;

    fn keep_tail(tail: &mut std::collections::VecDeque<String>, line: String) {
        if tail.len() == TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }

    /// The last [`TAIL_LINES`] lines of a child stream; memory stays bounded.
    async fn tail_lines(stream: impl tokio::io::AsyncRead + Unpin) -> Vec<String> {
        let mut tail = std::collections::VecDeque::new();
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            keep_tail(&mut tail, line);
        }
        tail.into()
    }

    /// Builds a template of `spec` created at `created` without holding it in use, as a process
    /// that has since exited would have left it.
    async fn template_left_behind(
        pg: &PostgresService,
        spec: TemplateSpec<'_>,
        runs: &Arc<AtomicUsize>,
        created: u64,
    ) -> String {
        let names = template_names(&spec, "postgres");
        let lock = connect_single(pg.admin_url()).await;
        let key = advisory_key(&format!("build:{}", names.family));
        execute(&lock, &format!("SELECT pg_advisory_lock({key})")).await;
        let name = pg
            .ensure_published(&lock, &names, counting_build(runs), created)
            .await;
        execute(&lock, &format!("SELECT pg_advisory_unlock({key})")).await;
        close(lock).await;
        name
    }

    async fn drop_named(pg: &PostgresService, name: &str) {
        drop_database(pg.admin_url(), name).await.expect("drop");
    }

    /// A build that creates one table with one row and counts its runs.
    fn counting_build(
        runs: &Arc<AtomicUsize>,
    ) -> impl FnOnce(DatabaseConnection) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send
    {
        let runs = Arc::clone(runs);
        move |db| {
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                db.execute_unprepared("CREATE TABLE seeded (id BIGINT PRIMARY KEY)")
                    .await
                    .expect("create table");
                db.execute_unprepared("INSERT INTO seeded VALUES (7)")
                    .await
                    .expect("seed row");
            })
        }
    }

    async fn waiting_on_lock(pg: &PostgresService, key: i64) -> bool {
        let admin = connect_single(pg.admin_url()).await;
        let waiting = admin
            .query_one_raw(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT COUNT(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                 AND objsubid = 1 AND ((classid::bigint << 32) | objid::bigint) = $1",
                [key.into()],
            ))
            .await
            .expect("pg_locks")
            .and_then(|row| row.try_get_by_index::<i64>(0).ok())
            .unwrap_or(0);
        close(admin).await;
        waiting > 0
    }

    #[tokio::test]
    async fn per_test_databases_are_dropped_by_cleanup_and_by_drop() {
        let pg = postgres().await;
        let explicit = pg.database().await;
        let name = explicit.name().to_owned();
        assert!(test_database_created_at(&name).is_some());
        let connection = explicit.connect().await;
        connection
            .execute_unprepared("SELECT 1")
            .await
            .expect("usable");
        connection.close().await.expect("close");
        explicit.cleanup().await;
        assert!(!exists(&pg, &name).await, "explicit cleanup");

        let dropped = pg.database().await;
        let name = dropped.name().to_owned();
        // An open connection does not keep the database alive: the drop forces it.
        let connection = dropped.connect().await;
        drop(dropped);
        assert!(!exists(&pg, &name).await, "drop fallback");
        drop(connection);
    }

    #[tokio::test]
    async fn a_panicking_test_still_drops_its_database() {
        let pg = postgres().await;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let pg = pg.clone();
            async move {
                let database = pg.database().await;
                sender.send(database.name().to_owned()).expect("send name");
                panic!("test body failed");
            }
        });
        assert!(task.await.expect_err("panicked").is_panic());
        let name = receiver.await.expect("name");
        assert!(!exists(&pg, &name).await);
    }

    #[test]
    fn drop_completes_inside_a_current_thread_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (pg, name) = runtime.block_on(async {
            let pg = postgres().await;
            let database = pg.database().await;
            let name = database.name().to_owned();
            drop(database);
            (pg, name)
        });
        assert!(!runtime.block_on(exists(&pg, &name)));
    }

    #[tokio::test]
    async fn the_age_sweep_drops_only_old_forge_databases() {
        let pg = postgres().await;
        let random = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let old = format!("forge_t_{}_{random}", unix_now() - 7 * 3_600);
        let fresh = format!("forge_t_{}_{random}", unix_now());
        let foreign = format!("forge_x_{}_{random}", unix_now() - 7 * 3_600);
        let product = format!("asterdrive_it_{random}");
        for name in [&old, &fresh, &foreign, &product] {
            create_named(&pg, name).await;
        }
        // Another process may reclaim `old` first; the end state is what matters.
        let dropped = pg.reclaim_test_databases(Duration::from_hours(6)).await;
        assert!(!dropped.contains(&fresh), "{dropped:?}");
        assert!(!exists(&pg, &old).await);
        for name in [&fresh, &foreign, &product] {
            assert!(exists(&pg, name).await, "{name} kept");
            drop_named(&pg, name).await;
        }
    }

    #[tokio::test]
    async fn templates_are_built_once_published_immutable_and_cloned() {
        let pg = postgres().await;
        let product = product();
        let runs = Arc::new(AtomicUsize::new(0));
        let spec = TemplateSpec::new(&product, "v1");
        let template = pg.template(spec, counting_build(&runs)).await;
        let again = pg.template(spec, counting_build(&runs)).await;
        assert_eq!(template, again);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(template.name().starts_with(&format!("{product}_tpl_")));
        assert!(
            !select_one(&database_url(pg.admin_url(), template.name())).await,
            "a published template accepts no connections"
        );

        let clone = pg.database_from(&template).await;
        let connection = clone.connect().await;
        let row = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT id FROM seeded",
            ))
            .await
            .expect("query clone")
            .expect("seeded row");
        assert_eq!(row.try_get_by_index::<i64>(0).expect("id"), 7);
        connection
            .execute_unprepared("INSERT INTO seeded VALUES (8)")
            .await
            .expect("clone is writable");
        connection.close().await.expect("close");
        clone.cleanup().await;
        let second = pg.database_from(&template).await;
        let connection = second.connect().await;
        let count = connection
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT COUNT(*) FROM seeded",
            ))
            .await
            .expect("count")
            .and_then(|row| row.try_get_by_index::<i64>(0).ok());
        assert_eq!(count, Some(1), "writes to a clone never reach the template");
        connection.close().await.expect("close");
        second.cleanup().await;
        drop_named(&pg, template.name()).await;
    }

    /// Many clones of one template at once: cloning connects to the maintenance database, not
    /// the template, so concurrent clones do not trip "source database is being accessed".
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_clones_of_one_template_succeed() {
        let pg = postgres().await;
        let product = product();
        let runs = Arc::new(AtomicUsize::new(0));
        let template = pg
            .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
            .await;
        let clones: Vec<_> = (0..8)
            .map(|_| {
                let (pg, template) = (pg.clone(), template.clone());
                tokio::spawn(async move { pg.database_from(&template).await })
            })
            .collect();
        for clone in clones {
            let database = clone.await.expect("clone task");
            assert!(exists(&pg, database.name()).await);
            database.cleanup().await;
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop_named(&pg, template.name()).await;
    }

    /// Two builders at once: the second waits on the server lock while the first builds, then
    /// uses the published template without building.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_builders_build_one_template() {
        let pg = postgres().await;
        let product = product();
        let spec = TemplateSpec::new(&product, "v1");
        let names = template_names(&spec, "postgres");
        let runs = Arc::new(AtomicUsize::new(0));
        let pause = Pause::arm(format!("template.build_locked:{}", names.family));
        let first = tokio::spawn({
            let (pg, product, runs) = (pg.clone(), product.clone(), Arc::clone(&runs));
            async move {
                pg.template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
                    .await
            }
        });
        pause.reached().await;
        let second = tokio::spawn({
            let (pg, product, runs) = (pg.clone(), product.clone(), Arc::clone(&runs));
            async move {
                pg.template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
                    .await
            }
        });
        let key = advisory_key(&format!("build:{}", names.family));
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
                waiting_on_lock(&pg, key)
            })
            .await,
            "the second builder waits on the template lock"
        );
        assert!(!second.is_finished());
        pause.release();
        let first = first.await.expect("first builder");
        let second = second.await.expect("second builder");
        assert_eq!(first, second);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "built exactly once");
        drop_named(&pg, first.name()).await;
    }

    /// A builder process killed mid-build loses its server lock with its connection; the next
    /// builder drops the unpublished build and builds the template.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_builder_killed_mid_build_is_recovered() {
        if let Ok(product) = std::env::var(CHILD_ENV) {
            let pg = postgres().await;
            pg.template(TemplateSpec::new(&product, "v1"), |_db| async {
                println!("FORGE_TEMPLATE_BUILDING");
                std::future::pending::<()>().await;
            })
            .await;
            return;
        }
        let pg = postgres().await;
        let product = product();
        let names = template_names(&TemplateSpec::new(&product, "v1"), "postgres");
        let mut child = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "postgres::tests::a_builder_killed_mid_build_is_recovered",
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(CHILD_ENV, &product)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn builder process");
        // Both streams are read concurrently and only their last lines kept, for the failure
        // report.
        let stderr = tokio::spawn(tail_lines(child.stderr.take().expect("stderr")));
        let mut stdout_tail = std::collections::VecDeque::new();
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let marker = tokio::time::timeout(Duration::from_mins(2), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("FORGE_TEMPLATE_BUILDING") {
                    return true;
                }
                keep_tail(&mut stdout_tail, line);
            }
            false
        })
        .await;
        if marker != Ok(true) {
            let status = child.try_wait().expect("child status");
            child.kill().await.ok();
            let stderr_tail = stderr.await.unwrap_or_default();
            panic!(
                "the builder process never reported its build ({marker:?}, exit {status:?})\n\
                 stdout tail:\n{}\nstderr tail:\n{}",
                Vec::from(stdout_tail).join("\n"),
                stderr_tail.join("\n")
            );
        }
        assert_eq!(
            names_like(&pg, &names.build_family).await.len(),
            1,
            "the build is in progress"
        );
        child.kill().await.expect("kill builder");

        let runs = Arc::new(AtomicUsize::new(0));
        let template = pg
            .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
            .await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(template.name().starts_with(&names.family));
        assert_eq!(
            names_like(&pg, &names.build_family).await,
            Vec::<String>::new(),
            "the unpublished build is gone"
        );
        drop_named(&pg, template.name()).await;
    }

    /// A build cancelled before it publishes leaves nothing a later builder trips over.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_build_is_recovered() {
        let pg = postgres().await;
        let product = product();
        let names = template_names(&TemplateSpec::new(&product, "v1"), "postgres");
        let pause = Pause::arm(format!("template.before_publish:{}", names.family));
        let builder = tokio::spawn({
            let (pg, product) = (pg.clone(), product.clone());
            async move {
                pg.template(TemplateSpec::new(&product, "v1"), |_db| async {})
                    .await
            }
        });
        pause.reached().await;
        builder.abort();
        assert!(builder.await.expect_err("cancelled").is_cancelled());
        drop(pause);
        let runs = Arc::new(AtomicUsize::new(0));
        let template = pg
            .template(TemplateSpec::new(&product, "v1"), counting_build(&runs))
            .await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop_named(&pg, template.name()).await;
    }

    /// A fingerprint change builds a new template. Templates of other fingerprints are swept by
    /// name age and liveness only: an old one nobody holds is dropped; a young one, and an old
    /// one a live process holds in use, are kept; a dead build is dropped whatever its age.
    #[tokio::test]
    async fn a_fingerprint_change_sweeps_by_name_age_and_liveness() {
        let pg = postgres().await;
        let product = product();
        let runs = Arc::new(AtomicUsize::new(0));
        let old = unix_now() - 7 * 3_600;

        let abandoned =
            template_left_behind(&pg, TemplateSpec::new(&product, "v1"), &runs, old).await;
        let v2 = pg
            .template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(!v2.name().starts_with(&abandoned));
        assert!(!exists(&pg, &abandoned).await, "old and unused: swept");

        let held = template_left_behind(&pg, TemplateSpec::new(&product, "v1"), &runs, old).await;
        inuse::hold(
            pg.admin_url(),
            format!(
                "SELECT pg_advisory_lock_shared({})",
                advisory_key(&format!("use:{held}"))
            ),
        )
        .await;
        pg.template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(
            exists(&pg, &held).await,
            "old but in use by a live process: kept"
        );
        drop_named(&pg, &held).await;

        let young =
            template_left_behind(&pg, TemplateSpec::new(&product, "v1"), &runs, unix_now()).await;
        pg.template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(exists(&pg, &young).await, "young: kept");
        drop_named(&pg, &young).await;

        // A dead build (no comment, no marker, any age) of another fingerprint.
        let dead =
            template_names(&TemplateSpec::new(&product, "v3"), "postgres").building_at(unix_now());
        create_named(&pg, &dead).await;
        pg.template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(!exists(&pg, &dead).await, "dead build: swept");

        assert_eq!(
            runs.load(Ordering::SeqCst),
            4,
            "three v1 builds, one v2 build reused after"
        );
        drop_named(&pg, v2.name()).await;
    }
}
