//! `PostgreSQL` containers for integration tests.
//!
//! The checkout's shared container provides isolated databases with automatic stale-resource
//! cleanup. Products own their migrations and seed data; this module owns database creation,
//! connection retry, and teardown mechanics.

use crate::database::connect_with_retry;
use crate::lifecycle::{
    ContainerSpec, DedicatedContainer, PublishedPorts, ensure_shared, shared_container_slot,
    start_dedicated,
};
use crate::state::{ContainerLease, ContainerStateLock};
use crate::suite::TestContainerSuite;
use sea_orm::{ConnectionTrait, DatabaseConnection};

const POSTGRES_TEST_SHM_SIZE_BYTES: u64 = 1024 * 1024 * 1024;
const POSTGRES_PORT: u16 = 5432;
/// How long a clone waits for other sessions (such as a fixture probe) to leave its template.
const TEMPLATE_BUSY_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// Handle to a `PostgreSQL` test container: the checkout's shared container, or a dedicated
/// one from [`Self::start_dedicated`].
pub struct PostgresTestContainer {
    admin_url: String,
    identity: String,
    suite: TestContainerSuite,
    /// Stable server scope for fixture state: the shared slot or the dedicated container name.
    server: String,
    service: String,
    // Fields drop in declaration order: the lease's final registry save runs before the
    // dedicated server (and with its last handle, its registry files) goes away.
    _lease: ContainerLease,
    /// The dedicated server, shared with every database handle derived from it so the server
    /// outlives them all.
    server_container: Option<std::sync::Arc<DedicatedContainer>>,
}

/// Isolated `PostgreSQL` database owned by one test process.
pub struct PostgresTestDatabase {
    name: String,
    url: String,
    admin_url: String,
    suite: TestContainerSuite,
    service: String,
    ownership: DatabaseOwnership,
    /// Server scope of the ownership record that a shared database's cleanup revokes.
    server: String,
    /// Catalog OID of the database instance this handle created.
    oid: u32,
    /// Set once cleanup completed; later calls do nothing.
    cleaned: std::sync::atomic::AtomicBool,
    /// Keeps a dedicated server alive while this handle exists, so `cleanup` can never reach a
    /// different server that later took over the same host port.
    _server: Option<std::sync::Arc<DedicatedContainer>>,
}

#[derive(Clone, Copy)]
enum DatabaseOwnership {
    Process,
    Shared,
}

impl PostgresTestContainer {
    /// Starts (or reuses) the checkout's shared `PostgreSQL` container with
    /// `postgres`/`postgres` credentials.
    ///
    /// Every suite of the checkout shares this server; the suite namespaces the registry of
    /// per-test databases and fixtures. A reused container that is stopped or lost its port
    /// mapping is restarted in place (keeping its data) while test processes are registered
    /// on it, and recreated when none are. A running container that refuses connections is
    /// recreated only without registered processes; otherwise startup panics and names them.
    ///
    /// # Panics
    ///
    /// Panics when shared state, Docker, container startup, readiness, stale-database cleanup,
    /// or connection shutdown fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let spec = postgres_spec();
        let shared = ensure_shared(suite.checkout(), &spec, probe_postgres).await;
        // The registry is keyed by container instance: databases recorded against a replaced
        // container died with it and must never be dropped on its successor, where another
        // suite may have created the same name.
        let service = format!("postgres-{}", &shared.id[..12.min(shared.id.len())]);
        let stale_resources = register_and_prune(suite, &service);
        let server = shared_container_slot(suite.checkout(), &spec);
        Self::attach(
            suite,
            service,
            &shared.ports,
            (server, shared.id, None),
            &stale_resources,
        )
        .await
    }

    /// Starts a `PostgreSQL` server owned by this handle and removed when it drops.
    ///
    /// Use it only when a test needs a server distinct from the shared one, for example to
    /// compare two database instances. Isolated databases on the shared server are cheaper.
    ///
    /// # Panics
    ///
    /// Panics when shared state, Docker, container startup, or readiness fails.
    pub async fn start_dedicated(suite: &TestContainerSuite) -> Self {
        let (mut container, ports, server) =
            start_dedicated(suite.checkout(), &postgres_spec(), probe_postgres).await;
        // One registry per dedicated instance: two dedicated servers may hold the same database
        // name, and cleaning one must not unregister the other's.
        let service = format!(
            "postgres-dedicated-{}",
            &container.id()[..12.min(container.id().len())]
        );
        crate::state::register_dedicated_process(suite, &service);
        container.remove_registry_on_drop(suite, &service, &server);
        Self::attach(
            suite,
            service,
            &ports,
            (
                server,
                container.id().to_owned(),
                Some(std::sync::Arc::new(container)),
            ),
            &[],
        )
        .await
    }

    async fn attach(
        suite: &TestContainerSuite,
        service: String,
        ports: &PublishedPorts,
        (server, container_id, container): (
            String,
            String,
            Option<std::sync::Arc<DedicatedContainer>>,
        ),
        stale_resources: &[(String, Option<u32>)],
    ) -> Self {
        let admin_url = admin_url(ports);
        let fixture = Self {
            identity: format!("{admin_url}#{container_id}"),
            admin_url,
            suite: suite.clone(),
            server,
            _lease: ContainerLease::new(suite.clone(), service.clone()),
            service,
            server_container: container,
        };
        fixture.cleanup_databases(stale_resources).await;
        fixture
    }

    /// Returns the admin URL pointing at the default `postgres` database.
    #[must_use]
    pub fn admin_url(&self) -> &str {
        &self.admin_url
    }

    /// Reuses a migrated schema fixture or rebuilds it under the cross-process fixture lock.
    ///
    /// Forge owns container identity, connection probes, cleanup, creation, and state publication.
    /// The product callback owns migrations and seed data; all callback connections must close
    /// before it returns. It must not create or drop other test databases on this server:
    /// the build holds a database-name lock that such calls may share. Returns the template
    /// database name.
    ///
    /// # Panics
    /// Panics for invalid names, failed database operations, or a failed product callback.
    pub async fn ensure_schema_template<F, Fut>(
        &self,
        spec: crate::fixture::SchemaFixtureSpec<'_>,
        initialize: F,
    ) -> String
    where
        F: FnOnce(sea_orm::DatabaseConnection) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        use crate::fixture::{
            ServerTemplateScope, TemplateFixtureActions, TemplateFixtureSpec,
            ensure_server_template,
        };
        assert_valid_database_name(spec.resource);
        let scope = ServerTemplateScope::new(&self.suite, &self.server, &spec);
        ensure_server_template(
            &scope,
            TemplateFixtureSpec {
                fixture: &scope.owner,
                resource: spec.resource,
                container_identity: self.container_identity(),
                fingerprint: spec.fingerprint,
                producer_version: spec.producer_version,
            },
            TemplateFixtureActions {
                is_usable: |resource: String| async move {
                    assert_valid_database_name(&resource);
                    crate::database::fixture_is_usable(&database_url(&self.admin_url, &resource))
                        .await
                },
                build: || async move {
                    let _template = self
                        .create_database_inner(spec.resource, None, DatabaseOwnership::Shared)
                        .await;
                    let connection = connect_with_retry(
                        &database_url(&self.admin_url, spec.resource),
                        "PostgreSQL",
                    )
                    .await;
                    initialize(connection.clone()).await;
                    connection
                        .close()
                        .await
                        .expect("schema fixture connection should close");
                    spec.resource.to_owned()
                },
                cleanup: |resource: String| async move {
                    self.drop_shared_database_unlocked(&resource).await;
                },
            },
            |resource: String| async move {
                crate::database::database_exists(&self.admin_url, &resource).await
            },
        )
        .await
    }

    /// Returns the identity of the running server: its URL plus the Docker container id.
    ///
    /// It changes whenever the container is replaced, even when the new container happens to
    /// reuse the same host port, so fixture state of a removed server is never trusted.
    #[must_use]
    pub fn container_identity(&self) -> &str {
        &self.identity
    }

    /// Creates and registers an isolated database for a product test.
    ///
    /// # Panics
    ///
    /// Panics when the database name is invalid, shared state fails, or the admin connection,
    /// `CREATE DATABASE`, or connection shutdown fails.
    pub async fn create_database(&self, name: &str) -> PostgresTestDatabase {
        self.create_process_database(name, None).await
    }

    /// Creates and registers an isolated database cloned from `template`.
    ///
    /// Products still own the template contents, migrations, and seed data. This helper only
    /// provides the product-neutral `PostgreSQL` database lifecycle and safe identifier handling.
    ///
    /// # Panics
    ///
    /// Panics when either database name is invalid, shared state fails, or the admin connection,
    /// `CREATE DATABASE ... TEMPLATE ...`, or connection shutdown fails.
    pub async fn create_database_from_template(
        &self,
        name: &str,
        template: &str,
    ) -> PostgresTestDatabase {
        assert_valid_database_name(template);
        self.create_process_database(name, Some(template)).await
    }

    /// Creates a suite-scoped database for a product-owned reusable fixture.
    ///
    /// Unlike [`Self::create_database`], this resource survives the producer process. Products
    /// must use a separate locked fixture-state protocol to validate or invalidate its contents.
    ///
    /// # Panics
    ///
    /// Panics when the name is invalid, a database with this name already exists, its
    /// existence cannot be verified, or creation fails.
    pub async fn create_shared_database(&self, name: &str) -> PostgresTestDatabase {
        // Serialize with template builds of the same name on this server, and settle the name's
        // ownership record first: an existing database keeps its record (an interrupted DROP
        // may not have taken effect), while a confirmed-absent name voids any stale record left
        // by a DROP that committed before its record was cleared.
        let record = crate::fixture::lock_server_resource(&self.suite, &self.server, name).await;
        assert_valid_database_name(name);
        match crate::database::database_exists(&self.admin_url, name).await {
            Ok(false) => {
                // An in-progress build reserved the name and may not have created the database
                // yet: its owner must be able to recover, so the name stays taken. Only a
                // committed record whose database is gone is stale and voided.
                if let Some(reservation) = record.load().filter(|state| {
                    state.is_building() && state.container_identity() == self.container_identity()
                }) {
                    panic!(
                        "shared PostgreSQL test database name {name} is reserved by the in-progress \
                         build of fixture {:?}",
                        reservation.fixture()
                    );
                }
                record.clear();
            }
            Ok(true) => panic!("shared PostgreSQL test database {name} already exists"),
            Err(error) => {
                panic!("could not verify whether PostgreSQL test database {name} exists: {error}")
            }
        }
        let database = self
            .create_database_inner(name, None, DatabaseOwnership::Shared)
            .await;
        // Record the owning suite, so another suite cannot drop this database by name.
        record.publish(&crate::fixture::shared_database_record(
            &self.suite,
            self.container_identity(),
            name,
        ));
        database
    }

    /// Drops a suite-scoped fixture database and unregisters it.
    ///
    /// # Panics
    ///
    /// Panics when the name is invalid or database cleanup, connection, or shutdown fails.
    pub async fn drop_shared_database(&self, name: &str) {
        assert_valid_database_name(name);
        // Revoke the name's fixture ownership in the same lock, so a stale record can never
        // later authorize dropping a different database created under this name.
        let record = crate::fixture::lock_server_resource(&self.suite, &self.server, name).await;
        // Another suite on this server owns the name (a fixture template or a plain shared
        // database): dropping it would pull it out from under that suite's running tests.
        let own_prefix = format!("{}/", self.suite.name());
        if let Some(owner) = record.load().filter(|state| {
            state.container_identity() == self.container_identity()
                && !state.fixture().starts_with(&own_prefix)
        }) {
            panic!(
                "shared PostgreSQL test database {name} is owned by {:?} of another suite; only that \
                 suite may drop it",
                owner.fixture()
            );
        }
        self.drop_shared_database_unlocked(name).await;
        record.clear();
    }

    /// Drops a shared database and its registration without the server-resource lock; for
    /// template cleanup that already holds it.
    async fn drop_shared_database_unlocked(&self, name: &str) {
        let admin = connect_with_retry(&self.admin_url, "PostgreSQL").await;
        admin
            .execute_unprepared(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                quote_identifier(name)
            ))
            .await
            .unwrap_or_else(|error| {
                panic!("failed to drop shared PostgreSQL test database {name}: {error}")
            });
        admin.close().await.unwrap_or_else(|error| {
            panic!("failed to close PostgreSQL shared database admin connection: {error}")
        });

        self.forget_shared_resource(name);
    }

    /// Registers a suite-scoped product fixture that must outlive the producer process.
    ///
    /// This is for product-owned migrated template databases. Products must pair it with their
    /// own fingerprint-based invalidation and call [`Self::forget_shared_resource`] after
    /// dropping a superseded fixture.
    pub fn remember_shared_resource(&self, resource: &str) {
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        state.remember_shared_resource(resource);
        lock.save(&state);
    }

    /// Removes a suite-scoped product fixture after it was explicitly cleaned up.
    pub fn forget_shared_resource(&self, resource: &str) {
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        state.forget_shared_resource(resource);
        lock.save(&state);
    }

    /// Creates a process-owned database while holding the name's server-resource lock.
    ///
    /// A name with a fixture ownership record on this server (a committed template or an
    /// in-progress reservation) is refused, so the owning fixture can still recover it; per-test
    /// databases never take over a fixture's name.
    async fn create_process_database(
        &self,
        name: &str,
        template: Option<&str>,
    ) -> PostgresTestDatabase {
        assert_valid_database_name(name);
        let record = crate::fixture::lock_server_resource(&self.suite, &self.server, name).await;
        if let Some(owner) = record
            .load()
            .filter(|state| state.container_identity() == self.container_identity())
        {
            panic!(
                "PostgreSQL test database name {name} is owned by fixture {:?}; per-test \
                 databases must use another name",
                owner.fixture()
            );
        }
        self.create_database_inner(name, template, DatabaseOwnership::Process)
            .await
    }

    async fn create_database_inner(
        &self,
        name: &str,
        template: Option<&str>,
        ownership: DatabaseOwnership,
    ) -> PostgresTestDatabase {
        assert_valid_database_name(name);
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        // Remember whether this attempt adds the registration, so a failed create only undoes
        // its own addition and never a registration an earlier successful create made.
        let newly_registered = match ownership {
            DatabaseOwnership::Process => {
                let known = state.has_resource(std::process::id(), name);
                state.remember_current_process_resource(name);
                !known
            }
            DatabaseOwnership::Shared => {
                let known = state.shared_resources().iter().any(|shared| shared == name);
                state.remember_shared_resource(name);
                !known
            }
        };
        lock.save(&state);
        drop(lock);

        let admin = connect_with_retry(&self.admin_url, "PostgreSQL").await;
        let create_database = create_database_statement(name, template);
        // A clone needs its template free of other sessions. A concurrent fixture probe holds
        // one only briefly, and it runs under the template's own name lock, which this path
        // cannot also take (name locks are never nested), so a busy template is retried.
        // Attempts are never cancelled mid-statement (a cancelled CREATE could still commit).
        let deadline = std::time::Instant::now() + TEMPLATE_BUSY_WINDOW;
        let created = loop {
            match admin.execute_unprepared(&create_database).await {
                Err(error)
                    if template.is_some()
                        && crate::database::is_template_in_use(&error)
                        && std::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                outcome => break outcome,
            }
        };
        if let Err(error) = created {
            // A duplicate name belongs to someone else: drop this process's registration so a
            // later stale-resource cleanup never turns it into a DROP of their database.
            if newly_registered && crate::database::is_duplicate_database(&error) {
                let lock = ContainerStateLock::acquire(&self.suite, &self.service);
                let mut state = lock.load();
                match ownership {
                    DatabaseOwnership::Process => {
                        state.forget_resource(std::process::id(), name);
                    }
                    DatabaseOwnership::Shared => state.forget_shared_resource(name),
                }
                lock.save(&state);
            }
            panic!("failed to create PostgreSQL test database {name}: {error}");
        }
        // The database exists now: a failed close must not abandon it before it is identified.
        if let Err(error) = admin.close().await {
            tracing::warn!(%error, "failed to close PostgreSQL admin connection");
        }

        // Remember which database instance this handle created, so cleanup can never drop a
        // database another suite later created under the same name.
        // Every caller holds the name's server-resource lock, so the database under `name` is
        // still the one just created. If it cannot be identified, drop it now: without an OID,
        // no handle and no stale cleanup could ever remove it.
        let oid = match crate::database::postgres_database_oid(&self.admin_url, name).await {
            Ok(Some(oid)) => oid,
            Ok(None) => {
                self.abandon_created_database(name, ownership).await;
                panic!("PostgreSQL test database {name} vanished after creation")
            }
            Err(error) => {
                self.abandon_created_database(name, ownership).await;
                panic!("failed to identify PostgreSQL test database {name}: {error}")
            }
        };
        if matches!(ownership, DatabaseOwnership::Process) {
            // Stale cleanup after this process exits drops the name only while it still is
            // this instance. A crash before this point leaves the name without an instance,
            // which stale cleanup then leaves alone (a leak, never a foreign drop).
            let lock = ContainerStateLock::acquire(&self.suite, &self.service);
            let mut state = lock.load();
            state.remember_resource_instance(std::process::id(), name, oid);
            lock.save(&state);
        }
        PostgresTestDatabase {
            name: name.to_string(),
            url: database_url(&self.admin_url, name),
            admin_url: self.admin_url.clone(),
            suite: self.suite.clone(),
            service: self.service.clone(),
            server: self.server.clone(),
            ownership,
            oid,
            cleaned: std::sync::atomic::AtomicBool::new(false),
            _server: self.server_container.clone(),
        }
    }

    /// Drops a database this call just created but could not hand out, and its registration.
    ///
    /// Callers hold the name's server-resource lock. A failed drop keeps the registration and
    /// is logged; the caller panics either way.
    async fn abandon_created_database(&self, name: &str, ownership: DatabaseOwnership) {
        let admin = connect_with_retry(&self.admin_url, "PostgreSQL").await;
        let dropped = admin
            .execute_unprepared(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                quote_identifier(name)
            ))
            .await;
        let _ = admin.close().await;
        if let Err(error) = dropped {
            tracing::warn!(database = %name, %error, "failed to drop an unidentified test database");
            return;
        }
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        match ownership {
            DatabaseOwnership::Process => state.forget_resource(std::process::id(), name),
            DatabaseOwnership::Shared => state.forget_shared_resource(name),
        }
        lock.save(&state);
    }

    /// Drops databases left by exited processes, but only the instances they created.
    ///
    /// A name may have been dropped and re-created by another process since its owner exited;
    /// under the name's server-resource lock, the current OID must still match the one the
    /// owner recorded (taken when pruning, never re-read by name). Otherwise only the stale
    /// registration is forgotten.
    async fn cleanup_databases(&self, orphans: &[(String, Option<u32>)]) {
        if orphans.is_empty() {
            return;
        }
        let admin = connect_with_retry(&self.admin_url, "PostgreSQL").await;
        for (name, recorded) in orphans {
            let recorded = *recorded;
            let _resource =
                crate::fixture::lock_server_resource(&self.suite, &self.server, name).await;
            let current = crate::database::postgres_database_oid(&self.admin_url, name)
                .await
                .unwrap_or_else(|error| {
                    panic!("could not verify stale PostgreSQL test database {name}: {error}")
                });
            if recorded.is_some() && current == recorded {
                admin
                    .execute_unprepared(&format!(
                        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                        quote_identifier(name)
                    ))
                    .await
                    .unwrap_or_else(|error| {
                        panic!("failed to drop stale PostgreSQL test database {name}: {error}")
                    });
            } else if current.is_some() {
                tracing::debug!(
                    database = %name,
                    "stale registration names another database instance; leaving it in place"
                );
            }
            let lock = ContainerStateLock::acquire(&self.suite, &self.service);
            let mut state = lock.load();
            state.forget_orphan(name, recorded);
            lock.save(&state);
        }
        admin
            .close()
            .await
            .unwrap_or_else(|error| panic!("failed to close PostgreSQL admin connection: {error}"));
    }
}

/// Registers the current process on the suite registry and returns databases left by exited
/// processes. They stay recorded as pending orphans, apart from live registrations, until
/// their cleanup finishes, so an interrupted cleanup resumes next time.
///
/// Each database keeps the instance (OID) its exited owner recorded, so the cleanup can tell
/// it apart from a successor any process (this one included) creates under the same name.
fn register_and_prune(suite: &TestContainerSuite, service: &str) -> Vec<(String, Option<u32>)> {
    let lock = ContainerStateLock::acquire(suite, service);
    let mut state = lock.load();
    let stale_resources = state.collect_orphans_during_current_execution();
    state.register_current_process();
    lock.save(&state);
    stale_resources
}

fn postgres_spec() -> ContainerSpec {
    ContainerSpec {
        backend: "postgres",
        image: "postgres",
        tag: "16",
        ports: vec![POSTGRES_PORT],
        env: [
            ("POSTGRES_USER", "postgres"),
            ("POSTGRES_PASSWORD", "postgres"),
            ("POSTGRES_DB", "postgres"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect(),
        cmd: Vec::new(),
        shm_size: Some(POSTGRES_TEST_SHM_SIZE_BYTES),
        partition: None,
    }
}

fn admin_url(ports: &PublishedPorts) -> String {
    format!(
        "postgres://postgres:postgres@127.0.0.1:{}/postgres",
        ports.host_port(POSTGRES_PORT)
    )
}

async fn probe_postgres(ports: PublishedPorts) -> bool {
    crate::database::fixture_is_usable(&admin_url(&ports)).await
}

impl PostgresTestDatabase {
    /// Returns the isolated database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the connection URL for this database.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Connects to this database, retrying while the service becomes ready.
    ///
    /// # Panics
    ///
    /// Panics when the database does not accept a connection before the readiness timeout.
    pub async fn connect(&self) -> DatabaseConnection {
        connect_with_retry(&self.url, "PostgreSQL").await
    }

    /// Drops this database and removes it from the shared resource registry.
    ///
    /// # Panics
    ///
    /// Panics when the admin connection, database drop, connection shutdown, or shared-state
    /// update fails.
    pub async fn cleanup(&self) {
        use std::sync::atomic::Ordering;
        // Idempotent: once cleanup completed, the name may already belong to someone else.
        if self.cleaned.load(Ordering::SeqCst) {
            return;
        }
        // Creation and cleanup of a name serialize on the same server-resource lock; the
        // instance check and the DROP below happen while it is held.
        let record =
            crate::fixture::lock_server_resource(&self.suite, &self.server, &self.name).await;
        if self.cleaned.load(Ordering::SeqCst) {
            return;
        }
        // Drop only the instance this handle created. If the name is gone, an earlier attempt
        // already dropped it and only the bookkeeping is left; if it now has another OID, another
        // suite re-created it and it is not ours to drop. An unverifiable state drops nothing.
        let current = crate::database::postgres_database_oid(&self.admin_url, &self.name)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "could not verify PostgreSQL test database {} before dropping it: {error}",
                    self.name
                )
            });
        let (ours_or_gone, dropped_ours) = match current {
            Some(oid) if oid == self.oid => {
                let admin = connect_with_retry(&self.admin_url, "PostgreSQL").await;
                admin
                    .execute_unprepared(&format!(
                        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                        quote_identifier(&self.name)
                    ))
                    .await
                    .unwrap_or_else(|error| {
                        panic!(
                            "failed to drop PostgreSQL test database {}: {error}",
                            self.name
                        )
                    });
                admin.close().await.unwrap_or_else(|error| {
                    panic!("failed to close PostgreSQL admin connection: {error}")
                });
                (true, true)
            }
            Some(_) => (false, false),
            None => (true, false),
        };

        // The registration and the ownership record are keyed by name: while the name belongs
        // to a successor they describe that successor and stay untouched.
        if ours_or_gone {
            let lock = ContainerStateLock::acquire(&self.suite, &self.service);
            let mut state = lock.load();
            match self.ownership {
                DatabaseOwnership::Process => {
                    state.forget_resource(std::process::id(), &self.name);
                }
                DatabaseOwnership::Shared => state.forget_shared_resource(&self.name),
            }
            lock.save(&state);
            // Only the DROP of this handle's own instance proves that any ownership record of
            // the name is stale. Once the name is gone, a record may already be a successor's
            // reservation (a fixture build that has not created its database yet), so it stays.
            if dropped_ours && matches!(self.ownership, DatabaseOwnership::Shared) {
                record.clear();
            }
        }
        self.cleaned.store(true, Ordering::SeqCst);
    }
}

fn database_url(admin_url: &str, name: &str) -> String {
    admin_url.rsplit_once('/').map_or_else(
        || admin_url.to_string(),
        |(base, _)| format!("{base}/{name}"),
    )
}

fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn create_database_statement(name: &str, template: Option<&str>) -> String {
    template.map_or_else(
        || format!("CREATE DATABASE {}", quote_identifier(name)),
        |template| {
            format!(
                "CREATE DATABASE {} TEMPLATE {}",
                quote_identifier(name),
                quote_identifier(template)
            )
        },
    )
}

fn assert_valid_database_name(name: &str) {
    assert!(
        !name.is_empty()
            && name.len() <= 63
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
        "PostgreSQL test database name must be 1-63 ASCII alphanumeric or '_' characters: {name:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::{
        POSTGRES_TEST_SHM_SIZE_BYTES, assert_valid_database_name, create_database_statement,
        database_url, postgres_spec, probe_postgres, quote_identifier,
    };
    use crate::suite::TestContainerSuite;

    #[test]
    fn database_url_replaces_admin_database() {
        assert_eq!(
            database_url("postgres://user:pass@127.0.0.1:5432/postgres", "isolated"),
            "postgres://user:pass@127.0.0.1:5432/isolated"
        );
    }

    #[test]
    fn identifier_quoting_escapes_quotes() {
        assert_eq!(quote_identifier("test\"name"), "\"test\"\"name\"");
    }

    #[test]
    fn shared_memory_size_is_part_of_the_container_contract() {
        let spec = postgres_spec();
        assert_ne!(
            spec.fingerprint(),
            super::ContainerSpec {
                shm_size: Some(64 * 1024 * 1024),
                ..postgres_spec()
            }
            .fingerprint(),
            "changing shared memory must select a new container"
        );
    }

    /// Re-attributes `name` from this process to an exited process, as if that process had
    /// created it and died without cleaning up.
    #[cfg(unix)]
    async fn orphan(container: &super::PostgresTestContainer, name: &str) {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        register_as(container, dead, name).await;
        let lock = crate::state::ContainerStateLock::acquire(&container.suite, &container.service);
        let mut state = lock.load();
        state.forget_resource(std::process::id(), name);
        lock.save(&state);
    }

    /// Registers the current instance of `name` as created by `pid`.
    #[cfg(unix)]
    async fn register_as(container: &super::PostgresTestContainer, pid: u32, name: &str) {
        let oid = crate::database::postgres_database_oid(container.admin_url(), name)
            .await
            .unwrap()
            .unwrap();
        let lock = crate::state::ContainerStateLock::acquire(&container.suite, &container.service);
        let mut state = lock.load();
        state.remember_resource(pid, name);
        state.remember_resource_instance(pid, name, oid);
        lock.save(&state);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_cleanup_drops_only_the_instance_the_exited_process_created() {
        use super::PostgresTestContainer;
        use sea_orm::ConnectionTrait;
        let suite = TestContainerSuite::new("forge-postgres-stale-instance");
        let other = PostgresTestContainer::start(&TestContainerSuite::new(
            "forge-postgres-stale-successor",
        ))
        .await;
        let first = PostgresTestContainer::start(&suite).await;
        let unique = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let replaced = format!("stale_replaced_{unique}");
        let abandoned = format!("stale_abandoned_{unique}");

        // `abandoned` is still the instance its exited creator made: it is dropped.
        let _abandoned = first.create_database(&abandoned).await;
        orphan(&first, &abandoned).await;
        // `replaced` was dropped and re-created by another suite after its creator exited.
        let _replaced = first.create_database(&replaced).await;
        orphan(&first, &replaced).await;
        let admin = sea_orm::Database::connect(first.admin_url()).await.unwrap();
        admin
            .execute_unprepared(&format!("DROP DATABASE \"{replaced}\" WITH (FORCE)"))
            .await
            .unwrap();
        admin.close().await.unwrap();
        let successor = other.create_shared_database(&replaced).await;
        let successor_oid = crate::database::postgres_database_oid(other.admin_url(), &replaced)
            .await
            .unwrap();

        // The next start of the suite prunes the exited process's registrations.
        let _restarted = PostgresTestContainer::start(&suite).await;
        assert_eq!(
            crate::database::postgres_database_oid(other.admin_url(), &abandoned)
                .await
                .unwrap(),
            None,
            "the exited process's own database is dropped"
        );
        assert_eq!(
            crate::database::postgres_database_oid(other.admin_url(), &replaced)
                .await
                .unwrap(),
            successor_oid,
            "the successor under the same name survives"
        );
        let state = crate::state::ContainerStateLock::acquire(&suite, &first.service).load();
        assert!(
            !state.live_resources().contains(&replaced.as_str()),
            "the stale registration is forgotten"
        );
        successor.cleanup().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_cleanup_spares_a_successor_registered_in_the_same_suite() {
        use super::PostgresTestContainer;
        use sea_orm::ConnectionTrait;
        let suite = TestContainerSuite::new("forge-postgres-stale-same-suite");
        let container = PostgresTestContainer::start(&suite).await;
        let name = format!(
            "stale_same_suite_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let admin = sea_orm::Database::connect(container.admin_url())
            .await
            .unwrap();
        let create = format!("CREATE DATABASE \"{name}\"");
        let drop = format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)");

        // An exited process created `name`; its database was dropped behind the registry.
        admin.execute_unprepared(&create).await.unwrap();
        orphan(&container, &name).await;
        admin.execute_unprepared(&drop).await.unwrap();
        // A live process of the same suite then created and registered its own `name`.
        let mut live = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        admin.execute_unprepared(&create).await.unwrap();
        register_as(&container, live.id(), &name).await;
        let successor = crate::database::postgres_database_oid(container.admin_url(), &name)
            .await
            .unwrap();

        // Cleanup compares with the exited owner's OID, not with the live successor's.
        let _restarted = PostgresTestContainer::start(&suite).await;
        let survived = crate::database::postgres_database_oid(container.admin_url(), &name)
            .await
            .unwrap();
        let state = crate::state::ContainerStateLock::acquire(&suite, &container.service).load();
        live.kill().unwrap();
        live.wait().unwrap();
        admin.execute_unprepared(&drop).await.unwrap();
        admin.close().await.unwrap();
        assert_eq!(survived, successor, "the live successor survives");
        assert!(
            state.live_resources().contains(&name.as_str()),
            "the live process keeps its registration"
        );
    }

    #[tokio::test]
    async fn an_unidentifiable_new_database_is_dropped_and_unregistered() {
        let suite = TestContainerSuite::new("forge-postgres-abandon");
        let container = super::PostgresTestContainer::start(&suite).await;
        let name = format!(
            "forge_abandon_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let _created = container.create_database(&name).await;
        container
            .abandon_created_database(&name, super::DatabaseOwnership::Process)
            .await;
        assert_eq!(
            crate::database::postgres_database_oid(container.admin_url(), &name)
                .await
                .unwrap(),
            None
        );
        let state = crate::state::ContainerStateLock::acquire(&suite, &container.service).load();
        assert!(!state.live_resources().contains(&name.as_str()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_cleanup_keeps_this_processs_own_registration_of_the_name() {
        use super::PostgresTestContainer;
        use sea_orm::ConnectionTrait;
        let suite = TestContainerSuite::new("forge-postgres-stale-own-name");
        let container = PostgresTestContainer::start(&suite).await;
        let name = format!(
            "stale_own_name_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        // An exited process created `name`, and it was dropped behind the registry.
        let admin = sea_orm::Database::connect(container.admin_url())
            .await
            .unwrap();
        admin
            .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
            .await
            .unwrap();
        orphan(&container, &name).await;
        admin
            .execute_unprepared(&format!("DROP DATABASE \"{name}\" WITH (FORCE)"))
            .await
            .unwrap();
        admin.close().await.unwrap();
        // This very process then created its own `name`.
        let own = container.create_database(&name).await;

        let _restarted = PostgresTestContainer::start(&suite).await;
        assert!(
            crate::database::postgres_database_oid(container.admin_url(), &name)
                .await
                .unwrap()
                .is_some(),
            "this process's database survives"
        );
        let state = crate::state::ContainerStateLock::acquire(&suite, &container.service).load();
        assert!(
            state.live_resources().contains(&name.as_str()),
            "this process keeps its registration, so a crash still leaves it reclaimable"
        );
        own.cleanup().await;
    }

    #[tokio::test]
    async fn postgres_container_exposes_configured_shared_memory() {
        let suite = TestContainerSuite::new("forge-postgres-shm");
        let (container, _ports, _name) =
            crate::lifecycle::start_dedicated(suite.checkout(), &postgres_spec(), probe_postgres)
                .await;
        let output = crate::lifecycle::exec_stdout(
            container.id(),
            &["df", "-B1", "--output=size", "/dev/shm"],
        )
        .await;
        let capacity = output
            .lines()
            .find_map(|line| line.trim().parse::<u64>().ok())
            .expect("df output should contain the shared-memory capacity");

        assert!(
            capacity >= POSTGRES_TEST_SHM_SIZE_BYTES,
            "PostgreSQL test container shared memory must be at least {POSTGRES_TEST_SHM_SIZE_BYTES} bytes, got {capacity}"
        );
    }

    #[tokio::test]
    async fn dedicated_registry_files_go_with_the_last_handle() {
        let suite = TestContainerSuite::new("forge-postgres-dedicated-registry");
        let server = super::PostgresTestContainer::start_dedicated(&suite).await;
        let files = [
            suite.lock_path(&server.service),
            suite.state_path(&server.service),
        ];
        let database = server
            .create_database(&format!("forge_registry_{}", std::process::id()))
            .await;
        // A template leaves name-lock shards, ownership and template records for this server.
        let template = server
            .ensure_schema_template(
                crate::fixture::SchemaFixtureSpec {
                    fixture: "registry-template",
                    resource: "forge_registry_template",
                    fingerprint: "v1",
                    producer_version: "v1",
                },
                |_| async {},
            )
            .await;
        let servers = crate::fixture::server_lock_suite(&suite);
        let records = servers.fixture_state_path(&server.server);
        let directory = records.parent().unwrap().to_path_buf();
        let prefix = format!(
            "{}-",
            records
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .strip_suffix(".json")
                .unwrap()
        );
        let server_files = || crate::lifecycle::files_with_prefix(&directory, &prefix);
        assert!(server_files().len() >= 3, "{:?}", server_files());
        server.drop_shared_database(&template).await;
        drop(server);
        // A derived handle keeps the server and its registry alive.
        assert!(files[1].exists(), "the registry lives while a handle does");
        database.cleanup().await;
        drop(database);
        for file in &files {
            assert!(!file.exists(), "{} must be removed", file.display());
        }
        assert!(server_files().is_empty(), "{:?}", server_files());
    }

    #[tokio::test]
    async fn duplicate_create_leaves_no_registration_behind() {
        let first = super::PostgresTestContainer::start(&TestContainerSuite::new(
            "forge-postgres-duplicate-a",
        ))
        .await;
        let second_suite = TestContainerSuite::new("forge-postgres-duplicate-b");
        let second = super::PostgresTestContainer::start(&second_suite).await;
        let name = format!("forge_duplicate_{}", std::process::id());
        let database = first.create_database(&name).await;

        let attempt = std::panic::AssertUnwindSafe(second.create_database(&name));
        assert!(futures::FutureExt::catch_unwind(attempt).await.is_err());
        let registered = crate::state::ContainerStateLock::acquire(&second_suite, &second.service)
            .load()
            .live_resources()
            .iter()
            .any(|resource| *resource == name);
        assert!(
            !registered,
            "a duplicate name must not stay registered for cleanup"
        );

        // The same owner creating the name again must not lose its first registration.
        let again = std::panic::AssertUnwindSafe(first.create_database(&name));
        assert!(futures::FutureExt::catch_unwind(again).await.is_err());
        let still_registered =
            crate::state::ContainerStateLock::acquire(&first.suite, &first.service)
                .load()
                .has_resource(std::process::id(), &name);
        assert!(
            still_registered,
            "the earlier successful registration is kept"
        );
        database.cleanup().await;
    }

    #[test]
    fn database_creation_supports_an_optional_template() {
        assert_eq!(
            create_database_statement("isolated", None),
            "CREATE DATABASE \"isolated\""
        );
        assert_eq!(
            create_database_statement("isolated", Some("template")),
            "CREATE DATABASE \"isolated\" TEMPLATE \"template\""
        );
    }

    #[test]
    fn database_name_accepts_boundaries() {
        assert_valid_database_name("a");
        assert_valid_database_name(&"a".repeat(63));
        assert_valid_database_name("aster_product_123");
    }

    #[test]
    fn database_name_rejects_unsafe_or_oversized_values() {
        for name in ["", "has-hyphen", "has quote\"", "has space"] {
            assert!(
                std::panic::catch_unwind(|| assert_valid_database_name(name)).is_err(),
                "database name {name:?} should be rejected"
            );
        }
        let oversized = "a".repeat(64);
        assert!(std::panic::catch_unwind(|| assert_valid_database_name(&oversized)).is_err());
    }
}
