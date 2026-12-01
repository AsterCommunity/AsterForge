//! `MySQL` containers for integration tests.
//!
//! The checkout's shared container provides a root connection to the default `mysql` system
//! database. Creating per-test databases and granting product users stays with the product test
//! harness, which can register database names via [`MysqlTestContainer::remember_resource`] so
//! stale databases are pruned on later runs.

use crate::database::connect_with_retry;
use crate::lifecycle::{
    ContainerSpec, DedicatedContainer, PublishedPorts, ensure_shared, shared_container_slot,
    start_dedicated,
};
use crate::state::{ContainerLease, ContainerStateLock};
use crate::suite::TestContainerSuite;
use sea_orm::ConnectionTrait;

const MYSQL_PORT: u16 = 3306;

/// Table-definition cache used by the shared `MySQL` integration-test container.
///
/// Large test binaries may create hundreds of isolated schemas concurrently. `MySQL`'s default
/// cache is too small for that workload and can exhaust prepared-statement reprepare attempts.
pub const MYSQL_TEST_TABLE_DEFINITION_CACHE: u64 = 32_768;
/// Maximum simultaneous connections for nextest's process-per-test database pools.
pub const MYSQL_TEST_MAX_CONNECTIONS: u64 = 1_024;

/// Handle to a `MySQL` test container: the checkout's shared container, or a dedicated one
/// from [`Self::start_dedicated`].
pub struct MysqlTestContainer {
    root_url: String,
    identity: String,
    suite: TestContainerSuite,
    /// Stable server scope for fixture state: the shared slot or the dedicated container name.
    server: String,
    service: String,
    stale_resources: Vec<String>,
    // Fields drop in declaration order: the lease's final registry save runs before the
    // dedicated server and its registry files go away.
    _lease: ContainerLease,
    _container: Option<DedicatedContainer>,
}

impl MysqlTestContainer {
    /// Starts (or reuses) the checkout's shared `MySQL` container with `root`/`rootpass`
    /// credentials.
    ///
    /// Every suite of the checkout shares this server; the suite namespaces the registry of
    /// product resources and fixtures. The server starts with
    /// [`MYSQL_TEST_TABLE_DEFINITION_CACHE`] and [`MYSQL_TEST_MAX_CONNECTIONS`] as part of its
    /// container contract. A reused container that is stopped or lost its port mapping is
    /// restarted in place (keeping its data) while test processes are registered on it, and
    /// recreated when none are. A running container that refuses connections is recreated
    /// only without registered processes; otherwise startup panics and names them.
    ///
    /// # Panics
    ///
    /// Panics when shared state, Docker, container startup, or readiness fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let spec = mysql_spec();
        let shared = ensure_shared(suite.checkout(), &spec, probe_mysql).await;
        // The registry is keyed by container instance: schemas recorded against a replaced
        // container died with it and must never be handed out for dropping on its successor.
        let service = format!("mysql-{}", &shared.id[..12.min(shared.id.len())]);
        let stale_resources = register_and_prune(suite, &service);
        let server = shared_container_slot(suite.checkout(), &spec);
        Self::attach(
            suite,
            service,
            &shared.ports,
            (server, shared.id, None),
            stale_resources,
        )
    }

    /// Starts a `MySQL` server owned by this handle and removed when it drops.
    ///
    /// Use it only when a test needs a server distinct from the shared one, for example to
    /// compare two database instances.
    ///
    /// # Panics
    ///
    /// Panics when shared state, Docker, container startup, or readiness fails.
    pub async fn start_dedicated(suite: &TestContainerSuite) -> Self {
        let (mut container, ports, server) =
            start_dedicated(suite.checkout(), &mysql_spec(), probe_mysql).await;
        // One registry per dedicated instance: two dedicated servers may hold the same schema
        // name, and cleaning one must not unregister the other's.
        let service = format!(
            "mysql-dedicated-{}",
            &container.id()[..12.min(container.id().len())]
        );
        crate::state::register_dedicated_process(suite, &service);
        container.remove_registry_on_drop(suite, &service, &server);
        Self::attach(
            suite,
            service,
            &ports,
            (server, container.id().to_owned(), Some(container)),
            Vec::new(),
        )
    }

    fn attach(
        suite: &TestContainerSuite,
        service: String,
        ports: &PublishedPorts,
        (server, container_id, container): (String, String, Option<DedicatedContainer>),
        stale_resources: Vec<String>,
    ) -> Self {
        let root_url = root_url(ports.host_port(MYSQL_PORT));
        Self {
            identity: format!("{root_url}#{container_id}"),
            root_url,
            suite: suite.clone(),
            server,
            _lease: ContainerLease::new(suite.clone(), service.clone()),
            service,
            stale_resources,
            _container: container,
        }
    }

    /// Returns the root URL pointing at the `mysql` system database.
    #[must_use]
    pub fn root_url(&self) -> &str {
        &self.root_url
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
                    crate::database::fixture_is_usable(&self.database_url(&resource)).await
                },
                build: || async move {
                    self.create_shared_database_unlocked(spec.resource).await;
                    let connection =
                        connect_with_retry(&self.database_url(spec.resource), "MySQL").await;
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
                crate::database::database_exists(&self.root_url, &resource).await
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

    /// Builds a URL for a database created inside this container.
    #[must_use]
    pub fn database_url(&self, database: &str) -> String {
        self.root_url.rsplit_once('/').map_or_else(
            || self.root_url.clone(),
            |(base, _)| format!("{base}/{database}"),
        )
    }

    /// Returns resources left by test processes that no longer exist.
    #[must_use]
    pub fn stale_resources(&self) -> &[String] {
        &self.stale_resources
    }

    /// Registers a product-owned resource, such as a per-test database name.
    pub fn remember_resource(&self, resource: &str) {
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        state.remember_current_process_resource(resource);
        lock.save(&state);
    }

    /// Removes a resource after the product test harness cleaned it up.
    pub fn forget_resource(&self, resource: &str) {
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        state.forget_resource(std::process::id(), resource);
        lock.save(&state);
    }

    /// Removes multiple resources after the product test harness cleaned all of them up.
    pub fn forget_resources(&self, resources: &[String]) {
        if resources.is_empty() {
            return;
        }
        let lock = ContainerStateLock::acquire(&self.suite, &self.service);
        let mut state = lock.load();
        for resource in resources {
            state.forget_resource(std::process::id(), resource);
        }
        lock.save(&state);
    }

    /// Registers a suite-scoped product fixture that must outlive the producer process.
    ///
    /// This is for product-owned migrated template schemas. Products must pair it with their own
    /// fingerprint-based invalidation and call [`Self::forget_shared_resource`] after dropping a
    /// superseded fixture.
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

    /// Creates a suite-scoped database for a product-owned reusable fixture.
    ///
    /// Products own user grants, migrations, and fingerprint validation. This helper owns only
    /// the root-level database lifecycle and shared-resource registration.
    ///
    /// # Panics
    ///
    /// Panics when the name is invalid, a database with this name already exists, its existence
    /// cannot be verified, or database creation, connection, or shutdown fails.
    pub async fn create_shared_database(&self, name: &str) {
        assert_valid_database_name(name);
        // Serialize with template builds of the same name on this server, and settle the name's
        // ownership record first: an existing database keeps its record (an interrupted DROP
        // may not have taken effect), while a confirmed-absent name voids any stale record left
        // by a DROP that committed before its record was cleared.
        let record = crate::fixture::lock_server_resource(&self.suite, &self.server, name).await;
        match crate::database::database_exists(&self.root_url, name).await {
            Ok(false) => {
                // An in-progress build reserved the name and may not have created the database
                // yet: its owner must be able to recover, so the name stays taken. Only a
                // committed record whose database is gone is stale and voided.
                if let Some(reservation) = record.load().filter(|state| {
                    state.is_building() && state.container_identity() == self.container_identity()
                }) {
                    panic!(
                        "shared MySQL test database name {name} is reserved by the in-progress \
                         build of fixture {:?}",
                        reservation.fixture()
                    );
                }
                record.clear();
            }
            Ok(true) => panic!("shared MySQL test database {name} already exists"),
            Err(error) => {
                panic!("could not verify whether MySQL test database {name} exists: {error}")
            }
        }
        self.create_shared_database_unlocked(name).await;
        // Record the owning suite, so another suite cannot drop this database by name.
        record.publish(&crate::fixture::shared_database_record(
            &self.suite,
            self.container_identity(),
            name,
        ));
    }

    /// Creates and registers a shared database without the server-resource lock; for template
    /// builds that already hold it.
    async fn create_shared_database_unlocked(&self, name: &str) {
        assert_valid_database_name(name);
        // Remember whether this attempt adds the registration, so a failed create only undoes
        // its own addition.
        let newly_registered = {
            let lock = ContainerStateLock::acquire(&self.suite, &self.service);
            let mut state = lock.load();
            let known = state.shared_resources().iter().any(|shared| shared == name);
            state.remember_shared_resource(name);
            lock.save(&state);
            !known
        };

        let root = connect_with_retry(&self.root_url, "MySQL").await;
        if let Err(error) = root
            .execute_unprepared(&format!("CREATE DATABASE {}", quote_identifier(name)))
            .await
        {
            // A duplicate name belongs to someone else: never keep it registered for cleanup.
            if newly_registered && crate::database::is_duplicate_database(&error) {
                self.forget_shared_resource(name);
            }
            panic!("failed to create shared MySQL test database {name}: {error}");
        }
        root.close().await.unwrap_or_else(|error| {
            panic!("failed to close MySQL shared database admin connection: {error}")
        });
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
                "shared MySQL test database {name} is owned by {:?} of another suite; only that \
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
        assert_valid_database_name(name);
        let root = connect_with_retry(&self.root_url, "MySQL").await;
        root.execute_unprepared(&format!(
            "DROP DATABASE IF EXISTS {}",
            quote_identifier(name)
        ))
        .await
        .unwrap_or_else(|error| {
            panic!("failed to drop shared MySQL test database {name}: {error}")
        });
        root.close().await.unwrap_or_else(|error| {
            panic!("failed to close MySQL shared database admin connection: {error}")
        });
        self.forget_shared_resource(name);
    }
}

/// Registers the current process and returns resources left by processes of earlier runs,
/// re-attributed to this process until the product harness forgets them.
fn register_and_prune(suite: &TestContainerSuite, service: &str) -> Vec<String> {
    let lock = ContainerStateLock::acquire(suite, service);
    let mut state = lock.load();
    let stale_resources = state.prune_stale_before_current_execution();
    state.register_current_process();
    for resource in &stale_resources {
        state.remember_current_process_resource(resource);
    }
    lock.save(&state);
    stale_resources
}

fn mysql_spec() -> ContainerSpec {
    ContainerSpec {
        backend: "mysql",
        image: "mysql",
        tag: "8.4",
        ports: vec![MYSQL_PORT],
        env: vec![("MYSQL_ROOT_PASSWORD".to_owned(), "rootpass".to_owned())],
        cmd: vec![
            format!("--table-definition-cache={MYSQL_TEST_TABLE_DEFINITION_CACHE}"),
            format!("--max-connections={MYSQL_TEST_MAX_CONNECTIONS}"),
        ],
        shm_size: None,
        partition: None,
    }
}

async fn probe_mysql(ports: PublishedPorts) -> bool {
    crate::database::fixture_is_usable(&root_url(ports.host_port(MYSQL_PORT))).await
}

fn root_url(port: u16) -> String {
    format!("mysql://root:rootpass@127.0.0.1:{port}/mysql")
}

fn quote_identifier(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

fn assert_valid_database_name(name: &str) {
    assert!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
        "MySQL test database name must be 1-64 ASCII alphanumeric or '_' characters: {name:?}"
    );
}
