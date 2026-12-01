//! `MySQL` containers for integration tests.
//!
//! The checkout's shared container hosts every suite's databases (schemas). Each database Forge
//! creates is recorded in the server's own registry (see the crate documentation), which decides
//! who may drop it and lets the next start drop what exited processes left behind. Products own
//! their users, grants, migrations, and seed data.

use crate::database::connect_with_retry;
use crate::lifecycle::{
    ContainerSpec, DedicatedContainer, PublishedPorts, ensure_shared, start_dedicated,
};
use crate::registry::{Kind, REGISTRY_DATABASE, Registry};
use crate::suite::TestContainerSuite;
use sea_orm::{DatabaseConnection, DbBackend};
use std::sync::Arc;

/// Table-definition cache of the `MySQL` test server.
///
/// Large test binaries may create hundreds of isolated schemas concurrently. `MySQL`'s default
/// cache is too small for that workload and can exhaust prepared-statement reprepare attempts.
pub const MYSQL_TEST_TABLE_DEFINITION_CACHE: u64 = 32_768;
/// Maximum simultaneous connections for nextest's process-per-test database pools.
pub const MYSQL_TEST_MAX_CONNECTIONS: u64 = 1_024;
const MYSQL_PORT: u16 = 3306;

/// Handle to a `MySQL` test server: the checkout's shared container, or a dedicated one from
/// [`Self::start_dedicated`].
pub struct MysqlTestContainer {
    root_url: String,
    identity: String,
    suite: TestContainerSuite,
    registry: Registry,
    dedicated: Option<Arc<DedicatedContainer>>,
}

/// A `MySQL` database (schema) created through [`MysqlTestContainer`].
///
/// Dropping the handle does not drop the database: products often keep only its URL. A
/// per-test database belongs to the creating process; it is dropped by `cleanup()`, or by the
/// next start of the server after that process exits.
pub struct MysqlTestDatabase {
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

impl MysqlTestContainer {
    /// Starts (or reuses) the checkout's shared `MySQL` server with `root`/`rootpass`
    /// credentials, and drops the databases that exited test processes left on it.
    ///
    /// The server runs with [`MYSQL_TEST_TABLE_DEFINITION_CACHE`] and
    /// [`MYSQL_TEST_MAX_CONNECTIONS`] as part of its container contract. A reused container that
    /// is stopped or lost its port mapping is restarted in place (keeping its data) while other
    /// live test processes use it, and recreated when none do. A running container that refuses
    /// connections is recreated only without live users; otherwise startup panics and names
    /// them.
    ///
    /// # Panics
    ///
    /// Panics when lifecycle state, Docker, container startup, readiness, or the registry fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let shared = ensure_shared(suite.checkout(), &mysql_spec(), probe_mysql).await;
        let server = Self::attach(suite, &shared.ports, &shared.id, None).await;
        server.registry.sweep().await;
        server
    }

    /// Starts a `MySQL` server owned by this handle and removed when it and every database
    /// handle derived from it are dropped.
    ///
    /// # Panics
    ///
    /// Panics when Docker, container startup, readiness, or the registry fails.
    pub async fn start_dedicated(suite: &TestContainerSuite) -> Self {
        let (container, ports, _name) =
            start_dedicated(suite.checkout(), &mysql_spec(), probe_mysql).await;
        let id = container.id().to_owned();
        Self::attach(suite, &ports, &id, Some(Arc::new(container))).await
    }

    async fn attach(
        suite: &TestContainerSuite,
        ports: &PublishedPorts,
        container_id: &str,
        dedicated: Option<Arc<DedicatedContainer>>,
    ) -> Self {
        let root_url = root_url(ports);
        let registry = Registry::open(
            DbBackend::MySql,
            root_url.clone(),
            database_url(&root_url, REGISTRY_DATABASE),
        )
        .await;
        Self {
            identity: format!("{root_url}#{container_id}"),
            root_url,
            suite: suite.clone(),
            registry,
            dedicated,
        }
    }

    /// Returns the root URL pointing at the `mysql` system database.
    #[must_use]
    pub fn root_url(&self) -> &str {
        &self.root_url
    }

    /// Returns the identity of the running server: its URL plus the Docker container id.
    #[must_use]
    pub fn container_identity(&self) -> &str {
        &self.identity
    }

    /// Builds a root URL for a database on this server.
    #[must_use]
    pub fn database_url(&self, database: &str) -> String {
        database_url(&self.root_url, database)
    }

    /// Returns the schema template of `spec`, building it once per fingerprint.
    ///
    /// Same contract as `PostgresTestContainer::ensure_schema_template`: the template belongs to
    /// this suite's `spec.fixture`, concurrent callers wait for one builder, a half-built
    /// template of a gone process is rebuilt, and a renamed fixture's previous template is
    /// dropped. All of `initialize`'s connections must be closed when it returns.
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
        let url = self.database_url(spec.resource);
        // Boxed: the build state machine is large, and callers keep it in their own futures.
        Box::pin(self.registry.ensure_template(
            (self.suite.name(), spec.fixture),
            spec.resource,
            &spec.contents(),
            || async move {
                let connection = connect_with_retry(&url, "MySQL").await;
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
    /// The database is dropped by [`MysqlTestDatabase::cleanup`], or by the next start of the
    /// server after this process exits. Grants for product users stay with the product.
    ///
    /// # Panics
    ///
    /// Panics when the name is invalid or taken, exists without having been created through
    /// Forge, or cannot be created.
    pub async fn create_database(&self, name: &str) -> MysqlTestDatabase {
        self.create(name, Kind::Process).await
    }

    /// Creates a database owned by this suite that outlives this process.
    ///
    /// # Panics
    ///
    /// Panics like [`Self::create_database`].
    pub async fn create_shared_database(&self, name: &str) -> MysqlTestDatabase {
        self.create(name, Kind::Shared).await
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

    async fn create(&self, name: &str, kind: Kind) -> MysqlTestDatabase {
        assert_valid_database_name(name);
        // Boxed: the create state machine is large, and callers keep it in their own futures.
        let instance = Box::pin(self.registry.create(name, kind, self.suite.name(), None)).await;
        MysqlTestDatabase {
            name: name.to_owned(),
            url: self.database_url(name),
            suite: self.suite.name().to_owned(),
            kind,
            instance,
            registry: self.registry.clone(),
            cleaned: tokio::sync::Mutex::new(false),
            _dedicated: self.dedicated.clone(),
        }
    }
}

impl MysqlTestDatabase {
    /// Returns the database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the root connection URL for this database.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Connects to this database as root, retrying while the service becomes ready.
    ///
    /// # Panics
    ///
    /// Panics when the database does not accept a connection before the readiness timeout.
    pub async fn connect(&self) -> DatabaseConnection {
        connect_with_retry(&self.url, "MySQL").await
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
    crate::database::answers(&root_url(&ports), std::time::Duration::from_secs(5)).await
}

fn root_url(ports: &PublishedPorts) -> String {
    format!(
        "mysql://root:rootpass@127.0.0.1:{}/mysql",
        ports.host_port(MYSQL_PORT)
    )
}

fn database_url(root_url: &str, database: &str) -> String {
    root_url.rsplit_once('/').map_or_else(
        || root_url.to_owned(),
        |(base, _)| format!("{base}/{database}"),
    )
}

/// Names Forge may create or drop: 1-64 ASCII alphanumerics or `_`, never a system schema or
/// the registry.
fn assert_valid_database_name(name: &str) {
    assert!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
        "MySQL test database name must be 1-64 ASCII alphanumeric or '_' characters: {name:?}"
    );
    let lower = name.to_ascii_lowercase();
    assert!(
        ![
            "mysql",
            "sys",
            "information_schema",
            "performance_schema",
            REGISTRY_DATABASE,
        ]
        .contains(&lower.as_str()),
        "MySQL test database name {name:?} is reserved"
    );
}

#[cfg(test)]
mod tests {
    use super::{assert_valid_database_name, database_url, mysql_spec};

    #[test]
    fn database_url_replaces_the_system_database() {
        assert_eq!(
            database_url("mysql://root:rootpass@127.0.0.1:3306/mysql", "isolated"),
            "mysql://root:rootpass@127.0.0.1:3306/isolated"
        );
    }

    #[test]
    fn server_limits_are_part_of_the_container_contract() {
        let spec = mysql_spec();
        assert!(
            spec.cmd
                .iter()
                .any(|arg| arg.contains("table-definition-cache"))
        );
        assert!(spec.cmd.iter().any(|arg| arg.contains("max-connections")));
    }

    #[test]
    fn database_name_accepts_boundaries_and_rejects_reserved_names() {
        assert_valid_database_name("a");
        assert_valid_database_name(&"a".repeat(64));
        let oversized = "a".repeat(65);
        for name in [
            "",
            "has-hyphen",
            oversized.as_str(),
            "mysql",
            "SYS",
            super::REGISTRY_DATABASE,
        ] {
            assert!(
                std::panic::catch_unwind(|| assert_valid_database_name(name)).is_err(),
                "database name {name:?} should be rejected"
            );
        }
    }
}
