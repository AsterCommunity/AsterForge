//! Shared `PostgreSQL` service, per-test databases and immutable schema templates.
//!
//! ```ignore
//! let pg = aster_forge_test::postgres::postgres().await;
//! let template = pg
//!     .template(TemplateSpec::new("asterdrive", &fingerprint), |db| async move {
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

use sea_orm::{DatabaseBackend, DatabaseConnection};

use crate::database::{connect_with_retry, select_one};
use crate::docker::{ProbeFuture, ServiceCache, ServiceEndpoint, ServiceSpec};
use crate::inuse::UseLock;
use crate::resource::max_age;
use crate::server::{
    Admin, Backend, DatabaseGuard, UnpublishedBuild, acquire_template, advisory_key,
    create_database, database_url, new_guard, reclaim_test_databases,
};
use crate::template::{ParsedTemplate, TemplateKind, TemplateNames, TemplateSpec, template_names};

const POSTGRES_PORT: u16 = 5432;
/// How long a builder waits for another process's build of the same template.
const FAMILY_LOCK_TIMEOUT: Duration = Duration::from_mins(10);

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

/// The `PostgreSQL` side of the shared database protocol.
#[derive(Debug)]
pub(crate) struct Postgres;

impl Backend for Postgres {
    const NAME: &'static str = "PostgreSQL";
    const SQL: DatabaseBackend = DatabaseBackend::Postgres;
    const TEMPLATE_BACKEND: &'static str = "postgres";
    const LIST_DATABASES: &'static str =
        "SELECT datname::text FROM pg_database WHERE datname LIKE $1";

    fn quote(identifier: &str) -> String {
        format!("\"{}\"", identifier.replace('"', "\"\""))
    }

    async fn drop_database(admin: &Admin<Self>, name: &str) -> Result<(), String> {
        admin
            .try_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                Self::quote(name)
            ))
            .await
    }

    async fn lock_family(admin: &Admin<Self>, family: &str) {
        let key = advisory_key(&format!("build:{family}"));
        admin
            .execute(&format!(
                "SET lock_timeout = '{}s'",
                FAMILY_LOCK_TIMEOUT.as_secs()
            ))
            .await;
        let locked = admin
            .try_execute(&format!("SELECT pg_advisory_lock({key})"))
            .await;
        if let Err(error) = locked {
            let holders: Vec<i32> = admin
                .column(
                    "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
                     AND objsubid = 1 AND ((classid::bigint << 32) | objid::bigint) = $1",
                    vec![key.into()],
                )
                .await;
            panic!(
                "waited {FAMILY_LOCK_TIMEOUT:?} for the template build lock of {family}, held \
                 by PostgreSQL backend pid {holders:?} (inspect it in pg_stat_activity): {error}"
            );
        }
        admin.execute("RESET lock_timeout").await;
    }

    async fn try_lock_family(admin: &Admin<Self>, family: &str) -> bool {
        let key = advisory_key(&format!("build:{family}"));
        admin
            .scalar::<bool>(&format!("SELECT pg_try_advisory_lock({key})"), Vec::new())
            .await
            .unwrap_or(false)
    }

    async fn unlock_family(admin: &Admin<Self>, family: &str) {
        let key = advisory_key(&format!("build:{family}"));
        admin
            .execute(&format!("SELECT pg_advisory_unlock({key})"))
            .await;
    }

    async fn holds_family(admin: &Admin<Self>, family: &str) -> bool {
        let key = advisory_key(&format!("build:{family}"));
        admin
            .scalar::<bool>(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND granted \
                 AND mode = 'ExclusiveLock' AND pid = pg_backend_pid() AND objsubid = 1 \
                 AND ((classid::bigint << 32) | objid::bigint) = $1)",
                vec![key.into()],
            )
            .await
            .unwrap_or(false)
    }

    fn is_published(
        _admin: &Admin<Self>,
        _name: &str,
        parsed: &ParsedTemplate,
    ) -> impl Future<Output = bool> + Send {
        // The name says it: a `_tpb_` build is never published.
        std::future::ready(parsed.kind == TemplateKind::Published)
    }

    async fn in_use(admin: &Admin<Self>, template: &str) -> bool {
        let key = advisory_key(&format!("use:{template}"));
        let free = admin
            .scalar::<bool>(&format!("SELECT pg_try_advisory_lock({key})"), Vec::new())
            .await
            .unwrap_or(false);
        if free {
            admin
                .execute(&format!("SELECT pg_advisory_unlock({key})"))
                .await;
        }
        !free
    }

    fn use_lock(admin_url: &str, template: &str) -> UseLock {
        UseLock::Postgres {
            url: admin_url.to_owned(),
            key: advisory_key(&format!("use:{template}")),
        }
    }

    async fn begin_build(admin: &Admin<Self>, names: &TemplateNames, now: u64) -> UnpublishedBuild {
        let database = names.building_at(now);
        admin
            .execute(&format!("CREATE DATABASE {}", Self::quote(&database)))
            .await;
        UnpublishedBuild {
            database,
            published: names.published_at(now),
        }
    }

    async fn publish(admin: &Admin<Self>, build: UnpublishedBuild) -> String {
        let quoted = Self::quote(&build.database);
        // Refuse new connections first, then end the ones the build left, then publish: nothing
        // can connect in between and block the rename.
        admin
            .execute(&format!(
                "ALTER DATABASE {quoted} WITH ALLOW_CONNECTIONS false"
            ))
            .await;
        admin
            .execute(&format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = '{}' AND pid <> pg_backend_pid()",
                build.database
            ))
            .await;
        admin
            .execute(&format!(
                "ALTER DATABASE {quoted} RENAME TO {}",
                Self::quote(&build.published)
            ))
            .await;
        build.published
    }
}

/// Handle to the machine-wide shared `PostgreSQL` service.
#[derive(Clone, Debug)]
pub struct PostgresService {
    admin_url: String,
}

/// Ensures the shared `PostgreSQL` container and returns its handle.
///
/// The first call for a container in a process ensures and health-checks it and reclaims
/// per-test databases older than [`crate::resource::max_age`]; later calls return the cached
/// handle while the same container is still running.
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
/// timeout, logging failures through `tracing` instead of panicking. Open connections do not keep
/// it alive: the drop forces them closed.
#[derive(Debug)]
pub struct PostgresDatabase {
    guard: DatabaseGuard<Postgres>,
}

/// A published, immutable schema template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostgresTemplate {
    name: String,
}

impl PostgresTemplate {
    /// Template database name, `<product>_tpl_<fingerprint>_<created>`.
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
        PostgresDatabase {
            guard: create_database(&self.admin_url, |name| self.database_url(name)).await,
        }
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
        let guard = new_guard::<Postgres>(&self.admin_url, |name| self.database_url(name));
        let admin = Admin::<Postgres>::connect(&self.admin_url).await;
        admin
            .execute(&format!(
                "CREATE DATABASE {} TEMPLATE {}",
                Postgres::quote(guard.name()),
                Postgres::quote(&template.name)
            ))
            .await;
        admin.close().await;
        PostgresDatabase { guard }
    }

    /// Returns the published template for `spec`, building it first if no process has.
    ///
    /// Building happens at most once per fingerprint on the server: the builder holds the
    /// family's advisory lock on a pinned session (released by the server if the builder dies;
    /// waiting for it ends after ten minutes with a panic naming the holder), creates
    /// `<product>_tpb_<fingerprint>_<now>`, hands a connection to `build` (typically
    /// `run_product_migrations`), and publishes by disallowing connections, ending the ones
    /// `build` left, and renaming it to `<product>_tpl_<fingerprint>_<now>`. Other callers wait
    /// on the lock and then use the published template. Under the lock, builds of the family that
    /// are not published belong to a dead builder and are dropped. `build` must close every
    /// connection it opens.
    ///
    /// Before releasing the family lock, this process takes the template's "in use" lock for the
    /// rest of its life, so no sweep drops a template a live process uses. Afterwards, templates of
    /// the same product with another fingerprint are swept: dead builds always, published
    /// templates once their name is older than [`crate::resource::max_age`] and no process holds
    /// them in use, each while holding its family lock.
    ///
    /// # Panics
    ///
    /// Panics for an invalid spec, failed database operations, a panicking `build`, or a build
    /// lock that stays held for ten minutes.
    pub async fn template<F, Fut>(&self, spec: TemplateSpec<'_>, build: F) -> PostgresTemplate
    where
        F: FnOnce(DatabaseConnection) -> Fut,
        Fut: Future<Output = ()>,
    {
        let names = template_names(&spec, Postgres::TEMPLATE_BACKEND);
        PostgresTemplate {
            name: acquire_template::<Postgres, _, _>(&self.admin_url, &names, build).await,
        }
    }

    /// Drops per-test databases (Forge `forge_t_<time>_<random>` names only) older than
    /// `max_age`, never younger than [`crate::resource::MIN_MAX_AGE`]: per-test databases carry
    /// no liveness lock, so their age is what protects running tests. Runs automatically on the
    /// first [`postgres`] call of a process; exposed for explicit cleanup. Returns the dropped
    /// names.
    ///
    /// # Panics
    ///
    /// Panics when the catalog query or a drop fails.
    pub async fn reclaim_test_databases(&self, max_age: Duration) -> Vec<String> {
        reclaim_test_databases::<Postgres>(&self.admin_url, max_age).await
    }
}

impl PostgresDatabase {
    /// Database name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.guard.name()
    }

    /// Connection URL (user `postgres`).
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
        connect_with_retry(self.url(), Postgres::NAME).await
    }

    /// Drops the database now, terminating remaining connections.
    ///
    /// # Panics
    ///
    /// Panics when the admin connection or the drop fails.
    pub async fn cleanup(self) {
        self.guard.cleanup().await;
    }
}

/// Real-Docker contract tests against the shared `PostgreSQL` service. Each test uses its own
/// template product name, so tests never share a template.
#[cfg(test)]
mod tests {
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::AsyncReadExt;

    use sea_orm::{ConnectionTrait, Statement};

    use super::*;
    use crate::docker::unix_now;
    use crate::inuse;
    use crate::pause::Pause;
    use crate::resource::test_database_created_at;
    use crate::server::publish_under_lock;
    use crate::wait::wait_until;

    const CHILD_ENV: &str = "ASTER_FORGE_TEST_CHILD_TEMPLATE";

    async fn admin(pg: &PostgresService) -> Admin<Postgres> {
        Admin::connect(pg.admin_url()).await
    }

    fn product() -> String {
        format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
    }

    async fn exists(pg: &PostgresService, name: &str) -> bool {
        names_like(pg, name).await.iter().any(|found| found == name)
    }

    async fn create_named(pg: &PostgresService, name: &str) {
        let admin = admin(pg).await;
        admin
            .execute(&format!("CREATE DATABASE {}", Postgres::quote(name)))
            .await;
        admin.close().await;
    }

    async fn names_like(pg: &PostgresService, prefix: &str) -> Vec<String> {
        let admin = admin(pg).await;
        let names = admin.databases_with_prefix(prefix).await;
        admin.close().await;
        names
    }

    /// How much of each child stream the failure report keeps.
    const TAIL_BYTES: usize = 16 * 1024;

    /// The last [`TAIL_BYTES`] of a stream. Read in chunks, so memory stays bounded even for
    /// output without line breaks.
    #[derive(Default)]
    struct ByteTail(std::collections::VecDeque<u8>);

    impl ByteTail {
        fn push(&mut self, bytes: &[u8]) {
            self.0.extend(bytes);
            let excess = self.0.len().saturating_sub(TAIL_BYTES);
            self.0.drain(..excess);
        }

        fn contains(&mut self, needle: &[u8]) -> bool {
            self.0
                .make_contiguous()
                .windows(needle.len())
                .any(|window| window == needle)
        }

        fn text(&mut self) -> String {
            String::from_utf8_lossy(self.0.make_contiguous()).into_owned()
        }
    }

    /// Reads `stream` into `tail` until it ends, or until `marker` (matched across chunk
    /// boundaries, since the tail is far longer than a marker) appears; returns whether it did.
    async fn read_tail(
        stream: &mut (impl tokio::io::AsyncRead + Unpin),
        tail: &mut ByteTail,
        marker: Option<&[u8]>,
    ) -> bool {
        let mut chunk = [0_u8; 4096];
        loop {
            let read = match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return false,
                Ok(read) => read,
            };
            tail.push(&chunk[..read]);
            if marker.is_some_and(|marker| tail.contains(marker)) {
                return true;
            }
        }
    }

    #[test]
    fn the_byte_tail_is_bounded_and_finds_a_marker_across_chunks() {
        let mut tail = ByteTail::default();
        tail.push(&vec![b'x'; 3 * TAIL_BYTES]);
        assert_eq!(tail.0.len(), TAIL_BYTES);
        tail.push(b"...FORGE_TEMPLATE_");
        assert!(!tail.contains(b"FORGE_TEMPLATE_BUILDING"));
        tail.push(b"BUILDING");
        assert!(tail.contains(b"FORGE_TEMPLATE_BUILDING"));
        assert_eq!(tail.0.len(), TAIL_BYTES);
    }

    /// Builds a template of `spec` created at `created` without holding it in use, as a process
    /// that has since exited would have left it.
    async fn template_left_behind(
        pg: &PostgresService,
        spec: TemplateSpec<'_>,
        runs: &Arc<AtomicUsize>,
        created: u64,
    ) -> String {
        let names = template_names(&spec, Postgres::TEMPLATE_BACKEND);
        let admin = admin(pg).await;
        let lock = admin.lock_family(&names.family).await;
        let name = publish_under_lock(
            &admin,
            &lock,
            pg.admin_url(),
            &names,
            counting_build(runs),
            created,
        )
        .await;
        admin.unlock_family(lock).await;
        admin.close().await;
        name
    }

    async fn drop_named(pg: &PostgresService, name: &str) {
        let admin = admin(pg).await;
        Postgres::drop_database(&admin, name).await.expect("drop");
        admin.close().await;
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

    /// Backends holding (`granted`) or waiting for an advisory lock.
    async fn lock_sessions(pg: &PostgresService, key: i64, granted: bool) -> Vec<i32> {
        let admin = admin(pg).await;
        let pids = admin
            .column(
                "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted = $2 \
                 AND objsubid = 1 AND ((classid::bigint << 32) | objid::bigint) = $1",
                vec![key.into(), granted.into()],
            )
            .await;
        admin.close().await;
        pids
    }

    async fn waiting_on_lock(pg: &PostgresService, key: i64) -> bool {
        !lock_sessions(pg, key, false).await.is_empty()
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
            select_one(&database_url(pg.admin_url(), template.name()))
                .await
                .is_err(),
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
        let names = template_names(&spec, Postgres::TEMPLATE_BACKEND);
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
        let names = template_names(
            &TemplateSpec::new(&product, "v1"),
            Postgres::TEMPLATE_BACKEND,
        );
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
        // Both streams are read concurrently and only their last bytes kept, for the failure
        // report.
        let mut stderr_stream = child.stderr.take().expect("stderr");
        let stderr = tokio::spawn(async move {
            let mut tail = ByteTail::default();
            read_tail(&mut stderr_stream, &mut tail, None).await;
            tail.text()
        });
        let mut stdout_tail = ByteTail::default();
        let mut stdout = child.stdout.take().expect("stdout");
        let marker = tokio::time::timeout(
            Duration::from_mins(2),
            read_tail(
                &mut stdout,
                &mut stdout_tail,
                Some(b"FORGE_TEMPLATE_BUILDING"),
            ),
        )
        .await;
        if marker != Ok(true) {
            let status = child.try_wait().expect("child status");
            child.kill().await.ok();
            let stderr_tail = stderr.await.unwrap_or_default();
            panic!(
                "the builder process never reported its build ({marker:?}, exit {status:?})\n\
                 stdout tail:\n{}\nstderr tail:\n{}",
                stdout_tail.text(),
                stderr_tail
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
        let names = template_names(
            &TemplateSpec::new(&product, "v1"),
            Postgres::TEMPLATE_BACKEND,
        );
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
        // Older than the threshold the sweep uses, whatever `ASTER_TEST_RESOURCE_MAX_AGE_HOURS`
        // configures.
        let old =
            unix_now() - crate::resource::reclaim_age(crate::resource::max_age()).as_secs() - 3_600;

        let abandoned =
            template_left_behind(&pg, TemplateSpec::new(&product, "v1"), &runs, old).await;
        let v2 = pg
            .template(TemplateSpec::new(&product, "v2"), counting_build(&runs))
            .await;
        assert!(!v2.name().starts_with(&abandoned));
        assert!(!exists(&pg, &abandoned).await, "old and unused: swept");

        let held = template_left_behind(&pg, TemplateSpec::new(&product, "v1"), &runs, old).await;
        inuse::hold(Postgres::use_lock(pg.admin_url(), &held)).await;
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
        let dead = template_names(
            &TemplateSpec::new(&product, "v3"),
            Postgres::TEMPLATE_BACKEND,
        )
        .building_at(unix_now());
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

    /// The in-use keeper survives the loss of its session: the next lock reconnects and takes
    /// every lock the process held on that server again. The test uses its own keeper session
    /// (a distinct URL), so terminating it never touches other tests' locks.
    #[tokio::test]
    async fn the_in_use_keeper_reconnects_and_retakes_its_locks() {
        let pg = postgres().await;
        let url = format!("{}?application_name=forge_keeper_test", pg.admin_url());
        let first = format!(
            "forge_keeper_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let second = format!("{first}_b");
        let lock = |template: &str| UseLock::Postgres {
            url: url.clone(),
            key: advisory_key(&format!("use:{template}")),
        };
        let first_key = advisory_key(&format!("use:{first}"));
        inuse::hold(lock(&first)).await;
        let keepers = lock_sessions(&pg, first_key, true).await;
        assert_eq!(keepers.len(), 1, "{keepers:?}");
        let admin = admin(&pg).await;
        admin
            .execute(&format!("SELECT pg_terminate_backend({})", keepers[0]))
            .await;
        admin.close().await;
        assert!(
            wait_until(
                Duration::from_secs(10),
                Duration::from_millis(50),
                || async { lock_sessions(&pg, first_key, true).await.is_empty() }
            )
            .await,
            "the terminated session's locks are gone"
        );
        inuse::hold(lock(&second)).await;
        let fresh = lock_sessions(&pg, advisory_key(&format!("use:{second}")), true).await;
        assert_eq!(fresh.len(), 1, "held on a fresh session");
        assert_ne!(fresh, keepers);
        assert_eq!(
            lock_sessions(&pg, first_key, true).await,
            fresh,
            "the earlier lock is taken again on the fresh session"
        );
    }

    /// A keeper request to a server that never answers ends at its deadline, and does not
    /// delay a request to a healthy server meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_keeper_request_does_not_block_others() {
        let pg = postgres().await;
        // Accepts connections and never answers: a PostgreSQL handshake there hangs.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("listener");
        let port = listener.local_addr().expect("address").port();
        let (connected, first_connection) = tokio::sync::oneshot::channel();
        let silent = tokio::spawn(async move {
            let mut connected = Some(connected);
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
                if let Some(connected) = connected.take() {
                    let _ = connected.send(());
                }
            }
        });
        let slow = tokio::spawn(inuse::hold_within(
            UseLock::Postgres {
                url: format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres"),
                key: 1,
            },
            Duration::from_secs(5),
        ));
        // The slow request is already in the keeper (connecting) before the healthy one is sent,
        // so a keeper that served requests one at a time would delay the healthy one.
        first_connection.await.expect("the slow request connects");
        let template = format!(
            "forge_keeper_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let started = std::time::Instant::now();
        inuse::hold_within(
            Postgres::use_lock(pg.admin_url(), &template),
            Duration::from_secs(5),
        )
        .await
        .expect("the healthy server answers");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "not delayed by the silent server: {:?}",
            started.elapsed()
        );
        assert!(
            !slow.is_finished(),
            "the silent server's request is still waiting"
        );
        let error = slow
            .await
            .expect("slow request task")
            .expect_err("the silent server never answers");
        assert!(error.contains("within"), "{error}");
        silent.abort();
    }

    /// A request for a lock another session holds exclusively runs out of time without costing
    /// the locks the keeper already holds, and succeeds once the lock is free.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_contended_keeper_request_keeps_the_held_locks() {
        let pg = postgres().await;
        let url = format!("{}?application_name=forge_keeper_contended", pg.admin_url());
        let template = format!(
            "forge_keeper_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let held_key = advisory_key(&format!("use:{template}"));
        let contended_key = advisory_key(&format!("use:{template}_b"));
        inuse::hold(UseLock::Postgres {
            url: url.clone(),
            key: held_key,
        })
        .await;
        let holder = admin(&pg).await;
        holder
            .execute(&format!("SELECT pg_advisory_lock({contended_key})"))
            .await;
        let error = inuse::hold_within(
            UseLock::Postgres {
                url: url.clone(),
                key: contended_key,
            },
            Duration::from_secs(1),
        )
        .await
        .expect_err("held exclusively elsewhere");
        assert!(error.contains("within"), "{error}");
        assert_eq!(
            lock_sessions(&pg, held_key, true).await.len(),
            1,
            "the earlier lock is still held"
        );
        holder
            .execute(&format!("SELECT pg_advisory_unlock({contended_key})"))
            .await;
        holder.close().await;
        inuse::hold(UseLock::Postgres {
            url,
            key: contended_key,
        })
        .await;
        // Held on the keeper's session (a replaced session may still be closing).
        assert!(!lock_sessions(&pg, contended_key, true).await.is_empty());
        assert!(!lock_sessions(&pg, held_key, true).await.is_empty());
    }

    /// A template build lock held elsewhere blocks a builder: it waits (bounded by
    /// `lock_timeout`), and gets the lock once the holder releases it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_builder_waits_for_a_held_family_lock() {
        let pg = postgres().await;
        let family = format!(
            "forge_family_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let holder = admin(&pg).await;
        let held = holder.lock_family(&family).await;
        let waiter = tokio::spawn({
            let (pg, family) = (pg.clone(), family.clone());
            async move {
                let waiter = admin(&pg).await;
                let lock = waiter.lock_family(&family).await;
                waiter.unlock_family(lock).await;
                waiter.close().await;
            }
        });
        let key = advisory_key(&format!("build:{family}"));
        assert!(
            wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
                waiting_on_lock(&pg, key)
            })
            .await
        );
        holder.unlock_family(held).await;
        holder.close().await;
        waiter.await.expect("the waiter gets the lock");
    }
}
