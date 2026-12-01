//! Shared reusable `MySQL` container for integration tests.
//!
//! The container provides a root connection to the default `mysql` system database. Creating
//! per-test databases and granting product users stays with the product test harness, which can
//! register database names via [`crate::state::SharedContainerState::remember_resource`] so stale
//! databases are pruned on later runs.

use crate::containers::{ContainerSpec, ensure_shared};
use crate::database::{connect_with_retry, fixture_is_usable};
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

/// Handle to the suite's shared `MySQL` container.
pub struct MysqlTestContainer {
    root_url: String,
    suite: TestContainerSuite,
    stale_resources: Vec<String>,
    _lease: ContainerLease,
}

impl MysqlTestContainer {
    /// Starts (or reuses) the shared `MySQL` container with `root`/`rootpass` credentials.
    ///
    /// # Panics
    ///
    /// Panics when shared state, container startup, port discovery, readiness connection, or
    /// readiness connection shutdown fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let lock = ContainerStateLock::acquire(suite, "mysql");
        let mut state = lock.load();
        let stale_resources = state.prune_stale_before_current_execution();
        state.register_current_process();
        for resource in &stale_resources {
            state.remember_current_process_resource(resource);
        }
        lock.save(&state);
        drop(lock);

        // Server options are container arguments, so they survive restarts and are part of the
        // configuration fingerprint.
        let spec = ContainerSpec {
            service: "mysql",
            image: "mysql",
            tag: "8.4",
            env: vec!["MYSQL_ROOT_PASSWORD=rootpass".to_owned()],
            cmd: vec![
                format!("--table-definition-cache={MYSQL_TEST_TABLE_DEFINITION_CACHE}"),
                format!("--max-connections={MYSQL_TEST_MAX_CONNECTIONS}"),
            ],
            ports: &[MYSQL_PORT],
            shm_size: None,
        };
        let container = ensure_shared(suite, &spec, |endpoint| async move {
            fixture_is_usable(&root_url(endpoint.host_port(MYSQL_PORT))).await
        })
        .await;

        Self {
            root_url: root_url(container.endpoint.host_port(MYSQL_PORT)),
            suite: suite.clone(),
            stale_resources,
            _lease: ContainerLease::new(suite.clone(), "mysql"),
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
    /// before it returns. Returns the template database name.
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
        use crate::fixture::{TemplateFixtureActions, TemplateFixtureSpec, ensure_template_locked};
        assert_valid_database_name(spec.resource);
        ensure_template_locked(
            &self.suite,
            TemplateFixtureSpec {
                fixture: spec.fixture,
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
                    self.create_shared_database(spec.resource).await;
                    let connection = connect_with_retry(&self.database_url(spec.resource), "MySQL").await;
                    initialize(connection.clone()).await;
                    connection.close().await.expect("schema fixture connection should close");
                    spec.resource.to_owned()
                },
                cleanup: |resource: String| async move { self.drop_shared_database(&resource).await },
            },
        ).await
    }

    /// Returns a stable identity for the running suite container.
    #[must_use]
    pub fn container_identity(&self) -> &str {
        &self.root_url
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
        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
        let mut state = lock.load();
        state.remember_current_process_resource(resource);
        lock.save(&state);
    }

    /// Removes a resource after the product test harness cleaned it up.
    pub fn forget_resource(&self, resource: &str) {
        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
        let mut state = lock.load();
        state.forget_resource(std::process::id(), resource);
        lock.save(&state);
    }

    /// Removes multiple resources after the product test harness cleaned all of them up.
    pub fn forget_resources(&self, resources: &[String]) {
        if resources.is_empty() {
            return;
        }
        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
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
        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
        let mut state = lock.load();
        state.remember_shared_resource(resource);
        lock.save(&state);
    }

    /// Removes a suite-scoped product fixture after it was explicitly cleaned up.
    pub fn forget_shared_resource(&self, resource: &str) {
        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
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
    /// Panics when the name is invalid or database creation, connection, or shutdown fails.
    pub async fn create_shared_database(&self, name: &str) {
        assert_valid_database_name(name);
        self.remember_shared_resource(name);

        let root = connect_with_retry(&self.root_url, "MySQL").await;
        root.execute_unprepared(&format!("CREATE DATABASE {}", quote_identifier(name)))
            .await
            .unwrap_or_else(|error| {
                panic!("failed to create shared MySQL test database {name}: {error}")
            });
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
