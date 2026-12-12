//! Shared reusable `MySQL` container for integration tests.
//!
//! The container provides a root connection to the default `mysql` system database, isolated
//! per-test databases ([`MysqlTestContainer::create_database`]) and per-test users
//! ([`MysqlTestContainer::create_user`]). A product's own account model (its users and grants)
//! stays with the product test harness, which can also register the databases and users it
//! creates itself with [`MysqlTestContainer::remember_resource`]: the ones an exited process left
//! behind are dropped by the server, off the test's path, when a later process starts the
//! container (#484).

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "test support: a broken test environment panics with a message (crate docs)"
)]

use crate::database::connect_with_retry;
use crate::state::{ContainerLease, ContainerStateLock, SharedContainerEndpoint, TestResource};
use crate::suite::TestContainerSuite;
use sea_orm::{ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement};
use testcontainers::core::{ContainerAsync, IntoContainerPort};
use testcontainers::{GenericImage, ImageExt, runners::AsyncRunner};

/// Table-definition cache used by the shared `MySQL` integration-test container.
///
/// Large test binaries may create hundreds of isolated schemas concurrently. `MySQL`'s default
/// cache is too small for that workload and can exhaust prepared-statement reprepare attempts.
pub const MYSQL_TEST_TABLE_DEFINITION_CACHE: u64 = 32_768;
/// Maximum simultaneous connections for nextest's process-per-test database pools.
pub const MYSQL_TEST_MAX_CONNECTIONS: u64 = 1_024;

/// The schema that holds the one-shot reclaim events (#484). It holds no tables; it is never
/// registered, so no cleanup drops it.
const RECLAIM_SCHEMA: &str = "aster_forge_test_reclaim";
/// Resources one reclaim event drops.
const RECLAIM_BATCH: usize = 256;

/// Handle to the suite's shared `MySQL` container.
pub struct MysqlTestContainer {
    root_url: String,
    suite: TestContainerSuite,
    _container: Option<ContainerAsync<GenericImage>>,
    _lease: ContainerLease,
}

/// Isolated `MySQL` database owned by one test process.
pub struct MysqlTestDatabase {
    name: String,
    url: String,
    root_url: String,
    suite: TestContainerSuite,
}

/// `MySQL` user (`'name'@'%'`) owned by one test process.
pub struct MysqlTestUser {
    name: String,
    root_url: String,
    suite: TestContainerSuite,
}

impl MysqlTestContainer {
    /// Starts (or reuses) the shared `MySQL` container with `root`/`rootpass` credentials, then
    /// reclaims the databases and users registered by processes that no longer exist, of this
    /// run or an earlier one (never a live process's, never a suite-scoped fixture), off the
    /// test's path: the server drops them in a one-shot event while the test goes on (#484).
    ///
    /// # Panics
    ///
    /// Panics when shared state, container startup, port discovery, readiness connection, or
    /// readiness connection shutdown fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        crate::reap::reap_orphaned_containers(suite).await;
        let lock = ContainerStateLock::acquire(suite, "mysql");
        let mut state = lock.load();
        let stale_resources = state.prune_stale_during_current_execution();
        state.register_current_process();
        for resource in &stale_resources {
            state.remember_current_process_resource(resource);
        }
        let endpoint_identity = format!(
            "mysql:8.4/table-cache={MYSQL_TEST_TABLE_DEFINITION_CACHE}/max-connections={MYSQL_TEST_MAX_CONNECTIONS}/event-scheduler/{}",
            suite.container_name("mysql")
        );

        if let Some(port) = state
            .endpoint()
            .filter(|endpoint| endpoint.matches(&endpoint_identity))
            .map(SharedContainerEndpoint::port)
        {
            let root_url = root_url(port);
            if let Ok(root) = Database::connect(&root_url).await
                && root.close().await.is_ok()
            {
                lock.save(&state);
                drop(lock);
                let fixture = Self {
                    root_url,
                    suite: suite.clone(),
                    _container: None,
                    _lease: ContainerLease::new(suite.clone(), "mysql"),
                };
                fixture.reclaim(&stale_resources).await;
                return fixture;
            }
            state.clear_endpoint();
        }

        let container = suite
            .reusable_container(
                GenericImage::new("mysql", "8.4").with_exposed_port(IntoContainerPort::tcp(3306)),
                "mysql",
            )
            .with_env_var("MYSQL_ROOT_PASSWORD", "rootpass")
            .start()
            .await
            .expect("failed to start MySQL test container");
        let port = container
            .get_host_port_ipv4(IntoContainerPort::tcp(3306))
            .await
            .expect("MySQL test port should be exposed");
        let root_url = root_url(port);
        let root = connect_with_retry(&root_url, "MySQL").await;
        root.execute_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("SET GLOBAL table_definition_cache = {MYSQL_TEST_TABLE_DEFINITION_CACHE}"),
        ))
        .await
        .expect("failed to configure MySQL test table definition cache");
        root.execute_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("SET GLOBAL max_connections = {MYSQL_TEST_MAX_CONNECTIONS}"),
        ))
        .await
        .expect("failed to configure MySQL test max connections");
        // The reclaim events run on the event scheduler (#484); it is on by default, and stated
        // here so the endpoint identity can name it.
        root.execute_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SET GLOBAL event_scheduler = ON",
        ))
        .await
        .expect("failed to start the MySQL event scheduler");
        root.close()
            .await
            .expect("failed to close MySQL readiness probe connection");
        state.set_endpoint(SharedContainerEndpoint::new(endpoint_identity, port));
        lock.save(&state);
        drop(lock);

        let fixture = Self {
            root_url,
            suite: suite.clone(),
            _container: Some(container),
            _lease: ContainerLease::new(suite.clone(), "mysql"),
        };
        fixture.reclaim(&stale_resources).await;
        fixture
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

    /// Registers a product-owned resource, such as a per-test database, to this process.
    ///
    /// # Panics
    ///
    /// Panics when a user's name is not 1-32 ASCII alphanumeric or `_` characters (a database
    /// name is quoted, never validated), or shared state fails.
    pub fn remember_resource(&self, resource: &TestResource) {
        if let TestResource::User(name) = resource {
            assert_valid_user_name(name);
        }
        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
        let mut state = lock.load();
        state.remember_current_process_resource(resource);
        lock.save(&state);
    }

    /// Removes a resource after the product test harness cleaned it up.
    pub fn forget_resource(&self, resource: &TestResource) {
        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
        let mut state = lock.load();
        state.forget_resource(std::process::id(), resource);
        lock.save(&state);
    }

    /// Removes multiple resources after the product test harness cleaned all of them up.
    pub fn forget_resources(&self, resources: &[TestResource]) {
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

    /// Creates and registers an isolated database for a product test.
    ///
    /// The name is registered to this process before the database exists, so a run that dies
    /// before [`MysqlTestDatabase::cleanup`] leaves it to the next run's `start`.
    ///
    /// # Panics
    ///
    /// Panics when the database name is invalid, shared state fails, or the root connection,
    /// `CREATE DATABASE`, or connection shutdown fails.
    pub async fn create_database(&self, name: &str) -> MysqlTestDatabase {
        assert_valid_database_name(name);
        self.remember_resource(&TestResource::Database(name.to_owned()));

        let root = connect_with_retry(&self.root_url, "MySQL").await;
        root.execute_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("CREATE DATABASE {}", quote_identifier(name)),
        ))
        .await
        .unwrap_or_else(|error| panic!("failed to create MySQL test database {name}: {error}"));
        root.close()
            .await
            .unwrap_or_else(|error| panic!("failed to close MySQL admin connection: {error}"));

        MysqlTestDatabase {
            name: name.to_owned(),
            url: self.database_url(name),
            root_url: self.root_url.clone(),
            suite: self.suite.clone(),
        }
    }

    /// Creates and registers a user (`'name'@'%'`) with `password` and no privileges; grant it a
    /// test database with [`MysqlTestUser::grant_all_on`].
    ///
    /// The name is registered to this process before the user exists, so a run that dies before
    /// [`MysqlTestUser::cleanup`] leaves it, and its grants, to the next run's `start`.
    ///
    /// # Panics
    ///
    /// Panics when the name is not 1-32 ASCII alphanumeric or `_` characters, the password holds
    /// a backslash (its meaning in a string literal depends on the session's `sql_mode`), shared
    /// state fails, or the root connection, `CREATE USER`, or connection shutdown fails.
    pub async fn create_user(&self, name: &str, password: &str) -> MysqlTestUser {
        assert!(
            !password.contains('\\'),
            "MySQL test user password must not contain a backslash"
        );
        self.remember_resource(&TestResource::User(name.to_owned()));

        execute_as_root(
            &self.root_url,
            &format!(
                "CREATE USER {} IDENTIFIED BY {}",
                user_account(name),
                quote_string(password)
            ),
        )
        .await
        .unwrap_or_else(|error| panic!("failed to create MySQL test user {name}: {error}"));

        MysqlTestUser {
            name: name.to_owned(),
            root_url: self.root_url.clone(),
            suite: self.suite.clone(),
        }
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
        root.execute_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("CREATE DATABASE {}", quote_identifier(name)),
        ))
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
        root.execute_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("DROP DATABASE IF EXISTS {}", quote_identifier(name)),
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

    /// Reclaims the databases and users of exited processes without waiting for their drops.
    ///
    /// One query reads which of them still exist: the absent ones (dropped by an earlier reclaim,
    /// or never created) are forgotten. The rest stay registered to this process and go to the
    /// server as one-shot events of [`RECLAIM_BATCH`] drops each, which the event scheduler runs
    /// while the test goes on. When this process has exited, a later `start` finds them gone and
    /// forgets them, or hands the ones still there to a new event. An event keeps going past a
    /// drop that fails; the name stays registered and is tried again later.
    ///
    /// When the server can't take an event, the drops run here, as before #484, and the failure
    /// is reported on stderr. A failure to read what exists keeps everything registered.
    #[expect(
        clippy::print_stderr,
        reason = "test support runs without a logging subscriber; a reclaim it could not hand off is reported on the test's stderr"
    )]
    async fn reclaim(&self, resources: &[TestResource]) {
        if resources.is_empty() {
            return;
        }
        let root = connect_with_retry(&self.root_url, "MySQL").await;
        match present(&root, resources).await {
            Err(error) => eprintln!(
                "aster_forge_test: could not read which stale MySQL test resources exist \
                 (kept registered, retried later): {error}"
            ),
            Ok(present) => {
                let gone: Vec<TestResource> = resources
                    .iter()
                    .filter(|resource| !present.contains(resource))
                    .cloned()
                    .collect();
                self.forget_resources(&gone);
                for batch in present.chunks(RECLAIM_BATCH) {
                    if let Err(error) = schedule_drops(&root, batch).await {
                        eprintln!(
                            "aster_forge_test: the MySQL server took no reclaim event, \
                             dropping {} stale test resources now: {error}",
                            batch.len()
                        );
                        self.drop_now(&root, batch).await;
                    }
                }
            }
        }
        root.close()
            .await
            .unwrap_or_else(|error| panic!("failed to close MySQL admin connection: {error}"));
    }

    /// Drops `resources` one statement each, forgetting each once it is gone. A drop that fails
    /// keeps its resource registered and is reported on stderr.
    #[expect(
        clippy::print_stderr,
        reason = "test support runs without a logging subscriber; a stale resource it keeps is reported on the test's stderr"
    )]
    async fn drop_now(&self, root: &DatabaseConnection, resources: &[TestResource]) {
        for resource in resources {
            match root
                .execute_raw(Statement::from_string(
                    DatabaseBackend::MySql,
                    drop_statement(resource),
                ))
                .await
            {
                Ok(_) => self.forget_resource(resource),
                Err(error) => eprintln!(
                    "aster_forge_test: could not drop stale MySQL test resource {:?} \
                     (kept registered, retried later): {error}",
                    resource.name()
                ),
            }
        }
    }
}

/// The statement that drops `resource`: `DROP USER` also revokes the user's grants. A database
/// name a product registered is quoted, never validated; a user name was validated when
/// `remember_resource` registered it.
fn drop_statement(resource: &TestResource) -> String {
    match resource {
        TestResource::Database(name) => {
            format!("DROP DATABASE IF EXISTS {}", quote_identifier(name))
        }
        TestResource::User(name) => format!("DROP USER IF EXISTS {}", user_account(name)),
    }
}

/// Which of `resources` exist: one query over the schemata and one over the `'name'@'%'` users.
async fn present(
    root: &DatabaseConnection,
    resources: &[TestResource],
) -> Result<Vec<TestResource>, sea_orm::DbErr> {
    let databases: Vec<&str> = resources
        .iter()
        .filter_map(|resource| match resource {
            TestResource::Database(name) => Some(name.as_str()),
            TestResource::User(_) => None,
        })
        .collect();
    let users: Vec<&str> = resources
        .iter()
        .filter_map(|resource| match resource {
            TestResource::User(name) => Some(name.as_str()),
            TestResource::Database(_) => None,
        })
        .collect();
    let mut found: Vec<TestResource> = existing(
        root,
        "SELECT schema_name FROM information_schema.schemata WHERE schema_name IN",
        &databases,
    )
    .await?
    .into_iter()
    .map(TestResource::Database)
    .collect();
    found.extend(
        existing(
            root,
            "SELECT user FROM mysql.user WHERE host = '%' AND user IN",
            &users,
        )
        .await?
        .into_iter()
        .map(TestResource::User),
    );
    Ok(resources
        .iter()
        .filter(|resource| found.contains(resource))
        .cloned()
        .collect())
}

/// The names of `names` that `select` (a query ending in `IN`) returns; no query for no names.
async fn existing(
    root: &DatabaseConnection,
    select: &str,
    names: &[&str],
) -> Result<Vec<String>, sea_orm::DbErr> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    root.query_all_raw(Statement::from_sql_and_values(
        DatabaseBackend::MySql,
        format!("{select} ({})", vec!["?"; names.len()].join(", ")),
        names.iter().map(|name| (*name).into()),
    ))
    .await?
    .into_iter()
    .map(|row| row.try_get_by_index::<String>(0))
    .collect()
}

/// Creates a one-shot event that drops `resources` on the server, past any drop that fails.
/// `CREATE EVENT` is outside the prepared-statement protocol.
async fn schedule_drops(
    root: &DatabaseConnection,
    resources: &[TestResource],
) -> Result<(), sea_orm::DbErr> {
    let drops = resources
        .iter()
        .map(|resource| format!(" {};", drop_statement(resource)))
        .collect::<Vec<_>>()
        .concat();
    let event = format!(
        "{}.{}",
        quote_identifier(RECLAIM_SCHEMA),
        quote_identifier(&format!(
            "reclaim_{}",
            aster_forge_utils::id::new_uuid().replace('-', "")
        ))
    );
    for sql in [
        format!(
            "CREATE DATABASE IF NOT EXISTS {}",
            quote_identifier(RECLAIM_SCHEMA)
        ),
        format!(
            "CREATE EVENT {event} ON SCHEDULE AT CURRENT_TIMESTAMP ON COMPLETION NOT PRESERVE \
             DO BEGIN DECLARE CONTINUE HANDLER FOR SQLEXCEPTION BEGIN END;{drops} END"
        ),
    ] {
        #[expect(
            clippy::disallowed_methods,
            reason = "CREATE EVENT is outside the prepared-statement protocol; test support records no query metrics"
        )]
        root.execute_unprepared(&sql).await?;
    }
    Ok(())
}

impl MysqlTestDatabase {
    /// Returns the isolated database name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the root connection URL for this database.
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
        connect_with_retry(&self.url, "MySQL").await
    }

    /// Drops this database and removes it from the shared resource registry.
    ///
    /// # Panics
    ///
    /// Panics when the root connection, database drop, connection shutdown, or shared-state
    /// update fails.
    pub async fn cleanup(&self) {
        let root = connect_with_retry(&self.root_url, "MySQL").await;
        root.execute_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("DROP DATABASE IF EXISTS {}", quote_identifier(&self.name)),
        ))
        .await
        .unwrap_or_else(|error| {
            panic!("failed to drop MySQL test database {}: {error}", self.name)
        });
        root.close()
            .await
            .unwrap_or_else(|error| panic!("failed to close MySQL admin connection: {error}"));

        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
        let mut state = lock.load();
        state.forget_resource(
            std::process::id(),
            &TestResource::Database(self.name.clone()),
        );
        lock.save(&state);
    }
}

impl MysqlTestUser {
    /// Returns the user name (the host part is `%`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Grants this user every privilege on `database`.
    ///
    /// # Panics
    ///
    /// Panics when the root connection, `GRANT`, or connection shutdown fails.
    pub async fn grant_all_on(&self, database: &MysqlTestDatabase) {
        execute_as_root(
            &self.root_url,
            &format!(
                "GRANT ALL PRIVILEGES ON {}.* TO {}",
                quote_identifier(database.name()),
                user_account(&self.name)
            ),
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "failed to grant MySQL test user {} on {}: {error}",
                self.name,
                database.name()
            )
        });
    }

    /// Drops this user, with its grants, and removes it from the shared resource registry.
    ///
    /// # Panics
    ///
    /// Panics when the root connection, `DROP USER`, connection shutdown, or shared-state update
    /// fails.
    pub async fn cleanup(&self) {
        execute_as_root(
            &self.root_url,
            &format!("DROP USER IF EXISTS {}", user_account(&self.name)),
        )
        .await
        .unwrap_or_else(|error| panic!("failed to drop MySQL test user {}: {error}", self.name));

        let lock = ContainerStateLock::acquire(&self.suite, "mysql");
        let mut state = lock.load();
        state.forget_resource(std::process::id(), &TestResource::User(self.name.clone()));
        lock.save(&state);
    }
}

/// Runs one statement on a fresh root connection and closes it.
///
/// # Panics
///
/// Panics when the connection does not close.
async fn execute_as_root(root_url: &str, sql: &str) -> Result<(), sea_orm::DbErr> {
    let root = connect_with_retry(root_url, "MySQL").await;
    let result = root
        .execute_raw(Statement::from_string(DatabaseBackend::MySql, sql))
        .await;
    root.close()
        .await
        .unwrap_or_else(|error| panic!("failed to close MySQL admin connection: {error}"));
    result.map(|_| ())
}

fn root_url(port: u16) -> String {
    format!("mysql://root:rootpass@127.0.0.1:{port}/mysql")
}

fn quote_identifier(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

/// A string literal for a value without a backslash; `''` is a quote in every `sql_mode`.
fn quote_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The `'name'@'%'` account of a test user.
fn user_account(name: &str) -> String {
    format!("{}@'%'", quote_string(name))
}

fn assert_valid_user_name(name: &str) {
    assert!(
        !name.is_empty()
            && name.len() <= 32
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
        "MySQL test user name must be 1-32 ASCII alphanumeric or '_' characters: {name:?}"
    );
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
