//! `PostgreSQL` containers for integration tests.
//!
//! The checkout's shared container hosts every suite's databases. Each database Forge creates
//! is recorded in the server's own registry (see the crate documentation), which decides who
//! may drop it and lets the next start drop what exited processes left behind. Products own
//! their migrations and seed data; this module owns creation, connection retry, and teardown.

use crate::database::connect_with_retry;
use crate::lifecycle::{
    ContainerSpec, DedicatedContainer, PublishedPorts, ensure_shared, start_dedicated,
};
use crate::registry::{Kind, REGISTRY_DATABASE, Registry};
use crate::suite::TestContainerSuite;
use sea_orm::{DatabaseConnection, DbBackend};
use std::sync::Arc;

const POSTGRES_TEST_SHM_SIZE_BYTES: u64 = 1024 * 1024 * 1024;
const POSTGRES_PORT: u16 = 5432;

/// Handle to a `PostgreSQL` test server: the checkout's shared container, or a dedicated one
/// from [`Self::start_dedicated`].
pub struct PostgresTestContainer {
    admin_url: String,
    identity: String,
    suite: TestContainerSuite,
    registry: Registry,
    /// A dedicated server, shared with every database handle derived from it so it outlives
    /// them all.
    dedicated: Option<Arc<DedicatedContainer>>,
}

/// A `PostgreSQL` database created through [`PostgresTestContainer`].
///
/// Dropping the handle does not drop the database: products often keep only its URL. A
/// per-test database belongs to the creating process; it is dropped by `cleanup()`, or by the
/// next start of the server after that process exits.
pub struct PostgresTestDatabase {
    name: String,
    url: String,
    suite: String,
    kind: Kind,
    instance: String,
    registry: Registry,
    /// Whether `cleanup` completed; held across a cleanup so concurrent calls wait for it,
    /// and set only on success so a cancelled or failed cleanup can be retried.
    cleaned: tokio::sync::Mutex<bool>,
    _dedicated: Option<Arc<DedicatedContainer>>,
}

impl PostgresTestContainer {
    /// Starts (or reuses) the checkout's shared `PostgreSQL` server with `postgres`/`postgres`
    /// credentials, and drops the databases that exited test processes left on it.
    ///
    /// A reused container that is stopped or lost its port mapping is restarted in place
    /// (keeping its data) while other live test processes use it, and recreated when none do.
    /// A running container that refuses connections is recreated only without live users;
    /// otherwise startup panics and names them.
    ///
    /// # Panics
    ///
    /// Panics when lifecycle state, Docker, container startup, readiness, or the registry fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let shared = ensure_shared(suite.checkout(), &postgres_spec(), probe_postgres).await;
        let server = Self::attach(suite, &shared.ports, &shared.id, None).await;
        server.registry.sweep().await;
        server
    }

    /// Starts a `PostgreSQL` server owned by this handle and removed when it and every
    /// database handle derived from it are dropped.
    ///
    /// Use it only when a test needs a server distinct from the shared one, for example to
    /// compare two database instances. Databases on the shared server are cheaper.
    ///
    /// # Panics
    ///
    /// Panics when Docker, container startup, readiness, or the registry fails.
    pub async fn start_dedicated(suite: &TestContainerSuite) -> Self {
        let (container, ports, _name) =
            start_dedicated(suite.checkout(), &postgres_spec(), probe_postgres).await;
        let id = container.id().to_owned();
        Self::attach(suite, &ports, &id, Some(Arc::new(container))).await
    }

    async fn attach(
        suite: &TestContainerSuite,
        ports: &PublishedPorts,
        container_id: &str,
        dedicated: Option<Arc<DedicatedContainer>>,
    ) -> Self {
        let admin_url = admin_url(ports);
        let registry = Registry::open(
            DbBackend::Postgres,
            admin_url.clone(),
            database_url(&admin_url, REGISTRY_DATABASE),
        )
        .await;
        Self {
            // The container id changes when the container is replaced, even if its ports are
            // reused, so state keyed by this identity never outlives its server.
            identity: format!("{admin_url}#{container_id}"),
            admin_url,
            suite: suite.clone(),
            registry,
            dedicated,
        }
    }

    /// Returns the admin URL pointing at the default `postgres` database.
    #[must_use]
    pub fn admin_url(&self) -> &str {
        &self.admin_url
    }

    /// Returns the identity of the running server: its URL plus the Docker container id.
    #[must_use]
    pub fn container_identity(&self) -> &str {
        &self.identity
    }

    /// Returns the schema template of `spec`, building it once per fingerprint.
    ///
    /// The template is owned by this suite's `spec.fixture` and recorded in the server's
    /// registry: concurrent callers wait for one builder, a template left half-built by a
    /// process that died is rebuilt, a changed fingerprint rebuilds it, and after a rename the
    /// fixture's template under the previous name is dropped. `initialize` receives a
    /// connection to the new template; all its connections must be closed when it returns,
    /// and it must not create or drop other databases of this fixture.
    ///
    /// # Panics
    ///
    /// Panics for invalid names, a name owned by something else, failed database operations,
    /// or a failed `initialize`.
    pub async fn ensure_schema_template<F, Fut>(
        &self,
        spec: crate::fixture::SchemaFixtureSpec<'_>,
        initialize: F,
    ) -> String
    where
        F: FnOnce(DatabaseConnection) -> Fut,
        Fut: Future<Output = ()>,
    {
        assert_valid_database_name(spec.resource);
        crate::fixture::assert_valid_fixture_name(spec.fixture);
        let url = database_url(&self.admin_url, spec.resource);
        // Boxed: the build state machine is large, and callers keep it in their own futures.
        Box::pin(self.registry.ensure_template(
            (self.suite.name(), spec.fixture),
            spec.resource,
            &spec.contents(),
            || async move {
                let connection = connect_with_retry(&url, "PostgreSQL").await;
                initialize(connection.clone()).await;
                connection
                    .close()
                    .await
                    .expect("schema template connection should close");
            },
        ))
        .await;
        spec.resource.to_owned()
    }

    /// Creates an empty database owned by this process.
    ///
    /// The database is dropped by [`PostgresTestDatabase::cleanup`], or by the next start of
    /// the server after this process exits.
    ///
    /// # Panics
    ///
    /// Panics when the name is invalid or taken, exists without having been created through
    /// Forge, or cannot be created.
    pub async fn create_database(&self, name: &str) -> PostgresTestDatabase {
        self.create(name, Kind::Process, None).await
    }

    /// Creates a database owned by this process as a copy of `template`.
    ///
    /// Waits while `template` is being built by another process, and retries for a while
    /// when another session is connected to it.
    ///
    /// # Panics
    ///
    /// Panics like [`Self::create_database`], or when the copy fails.
    pub async fn create_database_from_template(
        &self,
        name: &str,
        template: &str,
    ) -> PostgresTestDatabase {
        // Any well-formed source may be copied, including `template0`; only targets are
        // restricted to names Forge may own.
        assert_well_formed_database_name(template);
        self.create(name, Kind::Process, Some(template)).await
    }

    /// Creates a database owned by this suite that outlives this process.
    ///
    /// Products use it for their own reusable fixtures. Only this suite may drop it, through
    /// [`Self::drop_shared_database`] or the returned handle.
    ///
    /// # Panics
    ///
    /// Panics like [`Self::create_database`].
    pub async fn create_shared_database(&self, name: &str) -> PostgresTestDatabase {
        self.create(name, Kind::Shared, None).await
    }

    /// Drops a shared database or schema template of this suite; a no-op when it is absent.
    ///
    /// # Panics
    ///
    /// Panics when the name belongs to another suite or a test process, is being built right
    /// now, exists without having been created through Forge, or the drop fails.
    pub async fn drop_shared_database(&self, name: &str) {
        assert_valid_database_name(name);
        self.registry
            .drop_shared(name, self.suite.name(), None)
            .await;
    }

    async fn create(&self, name: &str, kind: Kind, template: Option<&str>) -> PostgresTestDatabase {
        assert_valid_database_name(name);
        // Boxed: the create state machine is large, and callers keep it in their own futures.
        let instance = Box::pin(
            self.registry
                .create(name, kind, self.suite.name(), template),
        )
        .await;
        PostgresTestDatabase {
            name: name.to_owned(),
            url: database_url(&self.admin_url, name),
            suite: self.suite.name().to_owned(),
            kind,
            instance,
            registry: self.registry.clone(),
            cleaned: tokio::sync::Mutex::new(false),
            _dedicated: self.dedicated.clone(),
        }
    }
}

impl PostgresTestDatabase {
    /// Returns the database name.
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

    /// Drops this database. Once it succeeded, calling it again (or after the name was dropped
    /// and created anew) does nothing; after a failure or cancellation it retries.
    ///
    /// # Panics
    ///
    /// Panics when the registry or the drop fails.
    pub async fn cleanup(&self) {
        let mut cleaned = self.cleaned.lock().await;
        if *cleaned {
            return;
        }
        match self.kind {
            Kind::Process => self.registry.drop_held(&self.name, &self.instance).await,
            Kind::Shared | Kind::Template => {
                self.registry
                    .drop_shared(&self.name, &self.suite, Some(&self.instance))
                    .await;
            }
        }
        *cleaned = true;
    }
}

pub(crate) fn postgres_spec() -> ContainerSpec {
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
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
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
    crate::database::answers(&admin_url(&ports), std::time::Duration::from_secs(5)).await
}

fn database_url(admin_url: &str, name: &str) -> String {
    admin_url.rsplit_once('/').map_or_else(
        || admin_url.to_owned(),
        |(base, _)| format!("{base}/{name}"),
    )
}

/// Names Forge may create or drop: well-formed, and never a system database or the registry.
fn assert_valid_database_name(name: &str) {
    assert_well_formed_database_name(name);
    assert!(
        !["postgres", "template0", "template1", REGISTRY_DATABASE].contains(&name),
        "PostgreSQL test database name {name:?} is reserved"
    );
}

/// 1-63 ASCII alphanumerics or `_`, which never need quoting beyond identifiers.
fn assert_well_formed_database_name(name: &str) {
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
        POSTGRES_TEST_SHM_SIZE_BYTES, assert_valid_database_name, database_url, postgres_spec,
        probe_postgres,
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
    fn shared_memory_size_is_part_of_the_container_contract() {
        assert_ne!(
            postgres_spec().fingerprint(),
            super::ContainerSpec {
                shm_size: Some(64 * 1024 * 1024),
                ..postgres_spec()
            }
            .fingerprint(),
            "changing shared memory must select a new container"
        );
    }

    #[test]
    fn reserved_names_are_valid_copy_sources_but_never_targets() {
        super::assert_well_formed_database_name("template0");
        assert!(std::panic::catch_unwind(|| assert_valid_database_name("template0")).is_err());
        assert!(
            std::panic::catch_unwind(|| super::assert_well_formed_database_name("a-b")).is_err()
        );
    }

    #[test]
    fn database_name_accepts_boundaries() {
        assert_valid_database_name("a");
        assert_valid_database_name(&"a".repeat(63));
        assert_valid_database_name("aster_product_123");
    }

    #[test]
    fn database_name_rejects_unsafe_oversized_or_reserved_values() {
        let oversized = "a".repeat(64);
        for name in [
            "",
            "has-hyphen",
            "has quote\"",
            "has space",
            oversized.as_str(),
            "postgres",
            "template1",
            super::REGISTRY_DATABASE,
        ] {
            assert!(
                std::panic::catch_unwind(|| assert_valid_database_name(name)).is_err(),
                "database name {name:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn a_sweep_spares_rows_of_other_live_processes_and_drops_those_of_gone_ones() {
        use sea_orm::ConnectionTrait;
        let suite = TestContainerSuite::new("forge-postgres-sweep-live");
        // A server of its own, swept explicitly: nothing else claims the planted rows.
        let server = super::PostgresTestContainer::start_dedicated(&suite).await;
        let (other, _held) = crate::lease::hold_another();
        let gone = "0".repeat(32);
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let (alive_name, gone_name) = (
            format!("sweep_alive_{unique}"),
            format!("sweep_gone_{unique}"),
        );
        let registry = sea_orm::Database::connect(super::database_url(
            server.admin_url(),
            super::REGISTRY_DATABASE,
        ))
        .await
        .unwrap();
        let admin = sea_orm::Database::connect(server.admin_url())
            .await
            .unwrap();
        for (name, holder) in [(&alive_name, &other), (&gone_name, &gone)] {
            // The database first: a concurrent start may reap the row as soon as it exists.
            admin
                .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
                .await
                .unwrap();
            registry
                .execute_unprepared(&format!(
                    "INSERT INTO resources (name, kind, suite, instance, holder, created) \
                     VALUES ('{name}', 'process', 'other-suite', '{holder}', '{holder}', TRUE)"
                ))
                .await
                .unwrap();
        }

        Box::pin(server.registry.sweep()).await;
        assert!(
            server.registry.exists(&alive_name).await,
            "another live process's database"
        );
        assert!(server.registry.get(&alive_name).await.is_some());
        assert!(
            !server.registry.exists(&gone_name).await,
            "a gone process's database"
        );
        assert!(server.registry.get(&gone_name).await.is_none());

        admin
            .execute_unprepared(&format!("DROP DATABASE \"{alive_name}\""))
            .await
            .unwrap();
        registry
            .execute_unprepared(&format!(
                "DELETE FROM resources WHERE name = '{alive_name}'"
            ))
            .await
            .unwrap();
        admin.close().await.unwrap();
        registry.close().await.unwrap();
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
            "PostgreSQL shared memory must be at least {POSTGRES_TEST_SHM_SIZE_BYTES} bytes, \
             got {capacity}"
        );
    }
}
