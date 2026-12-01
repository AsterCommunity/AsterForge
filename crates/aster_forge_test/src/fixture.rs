//! Cross-process suite fixture metadata.
//!
//! Containers and per-test databases are short-lived mechanics. A migrated template database or
//! schema snapshot is different: it is a suite-scoped product fixture that can be consumed by
//! many nextest processes after its producer exits. This module owns only the locked, atomic
//! metadata publication protocol; products own fixture names, contents, validation, and cleanup.
//!
// TODO(AsterFS): use the shared AsterFS private-state/atomic-publication primitives for both
// Unix and Windows; retain the cross-process fixture lock and fingerprint protocol here.

use crate::suite::TestContainerSuite;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::fs::{self, File};
#[cfg(not(unix))]
use std::io::{Read, Write};
use std::path::PathBuf;
#[cfg(not(unix))]
use std::sync::atomic::{AtomicU64, Ordering};

const FIXTURE_STATE_FORMAT_VERSION: u32 = 1;
/// Fingerprint of a reservation published before a server-scoped template is built. It never
/// matches a real fingerprint check because the build publishes the product fingerprint.
const BUILDING_FINGERPRINT: &str = "aster-forge-test:building";
#[cfg(not(unix))]
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically published identity of a suite-scoped product fixture.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct SuiteFixtureState {
    format_version: u32,
    fixture: String,
    container_identity: String,
    fingerprint: String,
    resource: String,
    producer_version: String,
}

impl SuiteFixtureState {
    /// Creates state for a fully initialized product fixture.
    #[must_use]
    pub fn new(
        fixture: impl Into<String>,
        container_identity: impl Into<String>,
        fingerprint: impl Into<String>,
        resource: impl Into<String>,
        producer_version: impl Into<String>,
    ) -> Self {
        let state = Self {
            format_version: FIXTURE_STATE_FORMAT_VERSION,
            fixture: fixture.into(),
            container_identity: container_identity.into(),
            fingerprint: fingerprint.into(),
            resource: resource.into(),
            producer_version: producer_version.into(),
        };
        state.assert_valid();
        state
    }

    /// Returns the product-defined fixture kind, such as `postgres-template`.
    #[must_use]
    pub fn fixture(&self) -> &str {
        &self.fixture
    }

    /// Returns the shared container identity this fixture was built in.
    #[must_use]
    pub fn container_identity(&self) -> &str {
        &self.container_identity
    }

    /// Returns the product-defined migration or schema fingerprint.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Returns the product-defined backing resource name.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// Returns the producer implementation version.
    #[must_use]
    pub fn producer_version(&self) -> &str {
        &self.producer_version
    }

    /// Whether this is the reservation of a build that has not completed yet.
    #[cfg(any(
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    pub(crate) fn is_building(&self) -> bool {
        self.fingerprint == BUILDING_FINGERPRINT
    }

    /// Returns whether state belongs to the requested fixture contract.
    #[must_use]
    pub fn matches(
        &self,
        fixture: &str,
        container_identity: &str,
        fingerprint: &str,
        producer_version: &str,
    ) -> bool {
        self.format_version == FIXTURE_STATE_FORMAT_VERSION
            && self.fixture == fixture
            && self.container_identity == container_identity
            && self.fingerprint == fingerprint
            && self.producer_version == producer_version
    }

    fn assert_valid(&self) {
        assert_eq!(
            self.format_version, FIXTURE_STATE_FORMAT_VERSION,
            "unsupported suite fixture state format version {}",
            self.format_version
        );
        for (field, value) in [
            ("fixture", self.fixture.as_str()),
            ("container_identity", self.container_identity.as_str()),
            ("fingerprint", self.fingerprint.as_str()),
            ("resource", self.resource.as_str()),
            ("producer_version", self.producer_version.as_str()),
        ] {
            assert!(
                !value.is_empty() && !value.contains(['\r', '\n']),
                "suite fixture state {field} must be a non-empty single-line value"
            );
        }
    }
}

/// Exclusive lock and atomic state file for one suite fixture.
///
/// Keep this guard for the complete validate-or-rebuild transaction. A producer that exits before
/// [`Self::publish`] leaves no visible fixture state, so the next process can safely clean the
/// product's deterministic candidate resource and rebuild it.
pub struct SuiteFixtureLock {
    file: File,
    #[cfg(unix)]
    directory: std::sync::Arc<aster_forge_utils::state_directory::StateDirectory>,
    state_path: PathBuf,
}

impl SuiteFixtureLock {
    /// Acquires the cross-process lock for one suite fixture.
    ///
    /// # Panics
    ///
    /// Panics when the fixture name is invalid or the lock file cannot be opened or locked.
    #[must_use]
    pub fn acquire(suite: &TestContainerSuite, fixture: &str) -> Self {
        let lock = Self::open(suite, fixture);
        lock.file
            .lock_exclusive()
            .unwrap_or_else(|error| panic!("failed to lock suite fixture state: {error}"));
        lock
    }

    async fn acquire_async(suite: &TestContainerSuite, fixture: &str) -> Self {
        Self::acquire_split_async(suite, fixture, fixture).await
    }

    /// Locks `lock_name` while exposing the state file of `state_name`, so many states can
    /// share a bounded set of lock files.
    async fn acquire_split_async(
        suite: &TestContainerSuite,
        lock_name: &str,
        state_name: &str,
    ) -> Self {
        loop {
            let suite = suite.clone();
            let lock_name = lock_name.to_owned();
            let state_name = state_name.to_owned();
            let acquired = tokio::task::spawn_blocking(move || {
                let lock = Self::open_split(&suite, &lock_name, &state_name);
                match lock.file.try_lock_exclusive() {
                    Ok(()) => Some(lock),
                    Err(error)
                        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                    {
                        None
                    }
                    Err(error) => panic!("failed to try suite fixture lock: {error}"),
                }
            })
            .await
            .expect("fixture lock task should complete");
            if let Some(lock) = acquired {
                return lock;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn open(suite: &TestContainerSuite, fixture: &str) -> Self {
        Self::open_split(suite, fixture, fixture)
    }

    fn open_split(suite: &TestContainerSuite, lock_name: &str, state_name: &str) -> Self {
        assert_valid_fixture_name(lock_name);
        assert_valid_fixture_name(state_name);
        let state_path = suite.fixture_state_path(state_name);
        let lock_path = suite.fixture_lock_path(lock_name);
        #[cfg(unix)]
        let file = suite
            .directory
            .open_lock(
                lock_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap(),
            )
            .unwrap_or_else(|error| panic!("unsafe test lock {}: {error}", lock_path.display()));
        #[cfg(not(unix))]
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap_or_else(|error| {
                panic!(
                    "failed to open suite fixture lock {}: {error}",
                    lock_path.display()
                )
            });
        Self {
            file,
            #[cfg(unix)]
            directory: suite.directory.clone(),
            state_path,
        }
    }

    /// Loads the last fully published state, or `None` when no fixture has been published.
    ///
    /// # Panics
    ///
    /// Panics when state cannot be read, decoded, or validated.
    #[must_use]
    pub fn load(&self) -> Option<SuiteFixtureState> {
        #[cfg(unix)]
        let raw = {
            let directory = &self.directory;
            match directory.read(
                self.state_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap(),
                16 * 1024 * 1024,
            ) {
                Ok(bytes) => String::from_utf8(bytes).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                Err(error) => panic!("unsafe fixture state: {error}"),
            }
        };
        #[cfg(not(unix))]
        let raw = {
            if !self.state_path.exists() {
                return None;
            }

            let mut raw = String::new();
            File::open(&self.state_path)
                .and_then(|mut file| file.read_to_string(&mut raw))
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to read suite fixture state {}: {error}",
                        self.state_path.display()
                    )
                });
            raw
        };
        if raw.trim().is_empty() {
            return None;
        }

        let state: SuiteFixtureState = serde_json::from_str(&raw).unwrap_or_else(|error| {
            panic!(
                "failed to parse suite fixture state {}: {error}",
                self.state_path.display()
            )
        });
        state.assert_valid();
        Some(state)
    }

    /// Atomically publishes a completed fixture state while this guard is held.
    ///
    /// # Panics
    ///
    /// Panics when state is invalid or its temporary file cannot be written or published.
    pub fn publish(&self, state: &SuiteFixtureState) {
        state.assert_valid();
        let payload = serde_json::to_vec(state)
            .unwrap_or_else(|error| panic!("failed to serialize suite fixture state: {error}"));
        #[cfg(unix)]
        self.directory
            .atomic_write(
                self.state_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap(),
                &payload,
            )
            .unwrap_or_else(|error| panic!("failed to publish fixture state: {error}"));
        #[cfg(not(unix))]
        {
            let temporary_path = self.state_path.with_extension(format!(
                "json.tmp-{}-{}",
                std::process::id(),
                TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));

            let mut temporary = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary_path)
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to create suite fixture temporary state {}: {error}",
                        temporary_path.display()
                    )
                });
            temporary
                .write_all(&payload)
                .and_then(|()| temporary.write_all(b"\n"))
                .and_then(|()| temporary.sync_all())
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to write suite fixture temporary state {}: {error}",
                        temporary_path.display()
                    )
                });
            drop(temporary);

            // `std::fs::rename` replaces an existing destination on Windows too
            // (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`), so the published state is never
            // deleted first: deleting it would leave a window in which a database exists without
            // its ownership record. A transient failure (for example a sharing violation from a
            // scanner) is retried; a persistent one keeps the previous state and fails loudly.
            let mut attempt = 0;
            while let Err(error) = fs::rename(&temporary_path, &self.state_path) {
                attempt += 1;
                if attempt >= 20 {
                    let _ = fs::remove_file(&temporary_path);
                    panic!(
                        "failed to publish suite fixture state {} (previous state kept): {error}",
                        self.state_path.display()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    /// Clears published state after product cleanup of a superseded fixture.
    ///
    /// # Panics
    ///
    /// Panics when an existing state file cannot be removed.
    pub fn clear(&self) {
        match fs::remove_file(&self.state_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!(
                "failed to clear suite fixture state {}: {error}",
                self.state_path.display()
            ),
        }
    }
}

/// Validates or rebuilds one product-owned schema/template fixture under the suite lock.
///
/// Forge owns locking, fingerprint comparison, cleanup ordering, and atomic state publication.
/// Products provide the resource probe, migration/seed builder, and cleanup operation.
#[derive(Clone, Copy)]
pub struct TemplateFixtureSpec<'a> {
    /// Product-defined fixture name used for the cross-process lock.
    pub fixture: &'a str,
    /// Deterministic resource name used to recover interrupted builds.
    pub resource: &'a str,
    /// Identity of the shared database/container holding the fixture.
    pub container_identity: &'a str,
    /// Product-defined schema or migration fingerprint.
    pub fingerprint: &'a str,
    /// Version of the product code that created the fixture.
    pub producer_version: &'a str,
}

/// Product-defined identity of a reusable migrated database.
#[derive(Clone, Copy)]
pub struct SchemaFixtureSpec<'a> {
    /// Lock/state key scoped to the test suite.
    pub fixture: &'a str,
    /// Deterministic database name; interrupted builds are removed before rebuilding.
    pub resource: &'a str,
    /// Product migration/schema fingerprint.
    pub fingerprint: &'a str,
    /// Product fixture implementation version.
    pub producer_version: &'a str,
}

/// Product-owned operations required to validate, build, and remove a reusable fixture.
pub struct TemplateFixtureActions<Check, Build, Cleanup> {
    /// Probes whether the named resource can be used. The name is owned so the async operation
    /// may outlive the fixture lock's borrow.
    pub is_usable: Check,
    /// Creates and initializes the resource, returning its name.
    pub build: Build,
    /// Removes an obsolete resource.
    pub cleanup: Cleanup,
}

/// Reuses a matching fixture or rebuilds and publishes it while holding its cross-process lock.
///
/// # Panics
/// Panics when fixture state is corrupt or lock/state filesystem operations fail.
pub async fn ensure_template_locked<Check, CheckFut, Build, BuildFut, Cleanup, CleanupFut>(
    suite: &TestContainerSuite,
    spec: TemplateFixtureSpec<'_>,
    actions: TemplateFixtureActions<Check, Build, Cleanup>,
) -> String
where
    Check: Fn(String) -> CheckFut,
    CheckFut: std::future::Future<Output = bool>,
    Build: FnOnce() -> BuildFut,
    BuildFut: std::future::Future<Output = String>,
    Cleanup: Fn(String) -> CleanupFut,
    CleanupFut: std::future::Future<Output = ()>,
{
    assert_valid_fixture_name(spec.fixture);
    ensure_template_locked_at(
        SuiteFixtureLock::acquire_async(suite, spec.fixture).await,
        None::<&fn(String) -> std::future::Ready<Result<bool, String>>>,
        spec,
        actions,
    )
    .await
}

/// [`ensure_template_locked`] with an explicit lock scope.
///
/// `lock_suite` and `lock_key` select the lock and state file; `spec.fixture` is recorded as
/// the owner. Database containers lock per server and physical resource name, so suites that
/// share a server serialize on the same database. A state owned by another fixture is a naming
/// conflict: it is reported instead of dropping the other owner's resource.
///
/// # Panics
/// Panics on an ownership conflict, corrupt state, or failed lock/state filesystem operations.
///
/// `reservation` turns on the server-scoped ownership protocol. It reports whether a database
/// with the resource name exists (through an admin connection, not connectability); a build
/// without a matching ownership record fails when the database exists or its existence cannot
/// be verified, and an ownership record is published before the database is touched.
pub(crate) async fn ensure_template_locked_at<
    Check,
    CheckFut,
    Build,
    BuildFut,
    Cleanup,
    CleanupFut,
    Exists,
    ExistsFut,
>(
    lock: SuiteFixtureLock,
    reservation: Option<&Exists>,
    spec: TemplateFixtureSpec<'_>,
    actions: TemplateFixtureActions<Check, Build, Cleanup>,
) -> String
where
    Check: Fn(String) -> CheckFut,
    CheckFut: std::future::Future<Output = bool>,
    Build: FnOnce() -> BuildFut,
    BuildFut: std::future::Future<Output = String>,
    Cleanup: Fn(String) -> CleanupFut,
    CleanupFut: std::future::Future<Output = ()>,
    Exists: Fn(String) -> ExistsFut,
    ExistsFut: std::future::Future<Output = Result<bool, String>>,
{
    assert_ne!(
        spec.fingerprint, BUILDING_FINGERPRINT,
        "{BUILDING_FINGERPRINT:?} is reserved for in-progress fixture builds"
    );
    assert_ne!(
        spec.fingerprint, SHARED_DATABASE_FINGERPRINT,
        "{SHARED_DATABASE_FINGERPRINT:?} is reserved for plain shared databases"
    );
    let expected = SuiteFixtureState::new(
        spec.fixture,
        spec.container_identity,
        spec.fingerprint,
        spec.resource,
        spec.producer_version,
    );
    let mut owned_on_this_server = false;
    let mut recorded = lock.load();
    // A plain shared database's record whose database is confirmed gone (dropped outside
    // Forge) is stale; anything else, including an unverifiable state, stays a conflict.
    if let (Some(state), Some(exists)) = (&recorded, reservation)
        && state.fingerprint() == SHARED_DATABASE_FINGERPRINT
        && state.container_identity() == spec.container_identity
        && matches!(exists(spec.resource.to_owned()).await, Ok(false))
    {
        lock.clear();
        recorded = None;
    }
    if let Some(state) = recorded {
        owned_on_this_server = state.container_identity() == spec.container_identity;
        // Ownership only binds within one server instance: state left by a replaced container
        // describes a database that no longer exists.
        assert!(
            state.container_identity() != spec.container_identity
                || state.fixture() == spec.fixture,
            "fixture resource {} is owned by fixture {:?}; fixture {:?} must use a different \
             resource name",
            spec.resource,
            state.fixture(),
            spec.fixture
        );
        if state.matches(
            spec.fixture,
            spec.container_identity,
            spec.fingerprint,
            spec.producer_version,
        ) && state.resource() == spec.resource
            && (actions.is_usable)(state.resource().to_owned()).await
        {
            return state.resource().to_owned();
        }
        if state.container_identity() == spec.container_identity
            && state.resource() != spec.resource
        {
            (actions.cleanup)(state.resource().to_owned()).await;
        }
        // With a reservation the building record below replaces this state, so the ownership
        // record is never absent while the database still exists.
        if reservation.is_none() {
            lock.clear();
        }
    }
    if let Some(exists) = reservation {
        // Without an ownership record on this server, an existing database is not ours to
        // drop: another suite may have created it, for example with `create_shared_database`.
        // A failed or timed-out check is not "absent": it stops the build before any DROP.
        if !owned_on_this_server {
            match exists(spec.resource.to_owned()).await {
                Ok(false) => {}
                Ok(true) => panic!(
                    "database {} already exists on this server without fixture ownership state; \
                     another suite may own it, so fixture {:?} must use a different resource \
                     name (or drop the database explicitly)",
                    spec.resource, spec.fixture
                ),
                Err(error) => panic!(
                    "could not verify whether database {} exists ({error}); refusing to build \
                     fixture {:?} over it",
                    spec.resource, spec.fixture
                ),
            }
        }
        // Record ownership before touching the database: if this build is cancelled, the owner
        // can retry while any other fixture still gets a conflict instead of dropping it.
        lock.publish(&SuiteFixtureState::new(
            spec.fixture,
            spec.container_identity,
            BUILDING_FINGERPRINT,
            spec.resource,
            spec.producer_version,
        ));
    }
    (actions.cleanup)(spec.resource.to_owned()).await;
    let resource = (actions.build)().await;
    assert_eq!(
        resource, spec.resource,
        "fixture builder must return its declared resource"
    );
    assert!(
        (actions.is_usable)(resource.clone()).await,
        "new fixture failed its usability probe"
    );
    lock.publish(&expected);
    resource
}

/// Lock scope of a database schema template on one server.
///
/// Suites of a checkout share database servers, so template locks and state are keyed by the
/// server (its stable slot, or the dedicated container name) and the physical database name,
/// not by suite. The owner `suite/fixture` is recorded so another suite reusing the same
/// physical name gets a conflict instead of silently dropping the first suite's template.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) struct ServerTemplateScope {
    lock_suite: TestContainerSuite,
    server: String,
    /// Records the logical template's current physical resource, to drop it on rename.
    logical_key: String,
    pub(crate) owner: String,
}

#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
impl ServerTemplateScope {
    pub(crate) fn new(
        suite: &TestContainerSuite,
        server: &str,
        spec: &SchemaFixtureSpec<'_>,
    ) -> Self {
        assert_valid_fixture_name(spec.fixture);
        let owner = format!("{}/{}", suite.name(), spec.fixture);
        Self {
            lock_suite: server_lock_suite(suite),
            server: server.to_owned(),
            logical_key: format!(
                "{server}-template-{}",
                crate::suite::stable_hash(owner.as_bytes())
            ),
            owner,
        }
    }
}

/// Lock key of a physical database on a server. Quoted identifiers make `Template` and
/// `template` two databases, while the lock and state files may live on a case-insensitive
/// file system, so the key carries a hash of the exact name next to a readable lowercase form.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
fn server_resource_key(server: &str, resource: &str) -> String {
    format!(
        "{server}-{}-{}",
        resource.to_ascii_lowercase(),
        crate::suite::stable_hash(resource.as_bytes())
    )
}

/// Takes the server-scoped lock of one physical database.
///
/// Every public operation that creates or drops a shared database by name holds it, so it
/// serializes with template builds of the same name (existence check, reservation, cleanup).
/// The returned lock also gives access to the name's ownership record.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) async fn lock_server_resource(
    suite: &TestContainerSuite,
    server: &str,
    resource: &str,
) -> SuiteFixtureLock {
    acquire_server_resource(&server_lock_suite(suite), server, resource).await
}

/// Fingerprint of a plain shared database's ownership record.
const SHARED_DATABASE_FINGERPRINT: &str = "aster-forge-test:shared-database";

/// Ownership record of a plain shared database, so only its suite may drop it by name.
///
/// The owner `<suite>/@shared-database` cannot collide with a fixture: fixture names never
/// contain `@`.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) fn shared_database_record(
    suite: &TestContainerSuite,
    container_identity: &str,
    name: &str,
) -> SuiteFixtureState {
    SuiteFixtureState::new(
        format!("{}/@shared-database", suite.name()),
        container_identity,
        SHARED_DATABASE_FINGERPRINT,
        name,
        "shared-database",
    )
}

/// Suite directory holding every server's name locks and ownership records.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) fn server_lock_suite(suite: &TestContainerSuite) -> TestContainerSuite {
    TestContainerSuite::with_checkout("aster-test-servers", suite.checkout_arc())
}

/// Number of lock files per server that physical database names are hashed onto.
///
/// Per-test databases get fresh names every run; one lock file per name would grow without
/// bound. Names share these shard locks (unrelated names only rarely wait on each other), while
/// ownership state stays per name and is only written for fixtures. Sharing is deadlock-free
/// only because Forge never holds two of these locks at once; schema callbacks, which run
/// under one, are documented not to create or drop other databases.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
const SERVER_RESOURCE_LOCK_SHARDS: u64 = 64;

/// Locks the shard of `resource` on `server` and exposes the name's own ownership state.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
async fn acquire_server_resource(
    lock_suite: &TestContainerSuite,
    server: &str,
    resource: &str,
) -> SuiteFixtureLock {
    let hash = crate::suite::stable_hash(resource.as_bytes());
    let shard = u64::from_str_radix(&hash, 16).unwrap_or_default() % SERVER_RESOURCE_LOCK_SHARDS;
    SuiteFixtureLock::acquire_split_async(
        lock_suite,
        &format!("{server}-shard-{shard:02}"),
        &server_resource_key(server, resource),
    )
    .await
}

/// Validates or rebuilds a database template on one server under its physical-name lock.
///
/// The logical template (`suite/fixture`) also records its current resource. When the product
/// renames the template, the previous database on the same server is dropped, but only while
/// its own state still exists and names this owner, so a resource another suite took over (or
/// created without fixture state) is never hit.
/// Lock order is always logical then physical.
///
/// # Panics
/// Panics on an ownership conflict, corrupt state, or failed lock/state filesystem operations.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
pub(crate) async fn ensure_server_template<
    Check,
    CheckFut,
    Build,
    BuildFut,
    Cleanup,
    CleanupFut,
    Exists,
    ExistsFut,
>(
    scope: &ServerTemplateScope,
    spec: TemplateFixtureSpec<'_>,
    actions: TemplateFixtureActions<Check, Build, Cleanup>,
    exists: Exists,
) -> String
where
    Exists: Fn(String) -> ExistsFut,
    ExistsFut: std::future::Future<Output = Result<bool, String>>,
    Check: Fn(String) -> CheckFut,
    CheckFut: std::future::Future<Output = bool>,
    Build: FnOnce() -> BuildFut,
    BuildFut: std::future::Future<Output = String>,
    Cleanup: Fn(String) -> CleanupFut,
    CleanupFut: std::future::Future<Output = ()>,
{
    let logical = SuiteFixtureLock::acquire_async(&scope.lock_suite, &scope.logical_key).await;
    let previous = logical.load();
    let TemplateFixtureActions {
        is_usable,
        build,
        cleanup,
    } = actions;
    // A rename target is recorded as pending before it is built. If that build was cancelled,
    // the target database may exist without being the current template; drop it (while its
    // own state proves it is ours) before working on another target. Lock order is logical,
    // then pending, then physical, and only this path takes the pending lock.
    let pending = SuiteFixtureLock::acquire_async(
        &scope.lock_suite,
        &format!("{}-pending", scope.logical_key),
    )
    .await;
    // The pending record survives until this call commits: a same-target retry keeps it (an
    // interrupted retry must still be found by the next rename), and a different, uncommitted
    // target is cleared only after its cleanup returned (cleanup panics on failure).
    let mut pending_is_current = false;
    if let Some(target) = pending.load() {
        let same_server = target.container_identity() == spec.container_identity;
        if same_server && target.resource() == spec.resource {
            pending_is_current = true;
        } else {
            // A pending target equal to the committed resource was committed just before the
            // pending record could be cleared; it is the current template, not an abandoned one.
            let committed = previous.as_ref().is_some_and(|previous| {
                previous.resource() == target.resource()
                    && previous.container_identity() == target.container_identity()
            });
            if !committed && same_server {
                drop_owned_template(scope, target.resource(), spec, &cleanup).await;
            }
            pending.clear();
        }
    }
    // A replaced template is recorded as retired before the replacement is committed. If the
    // retired one is not the committed template, the call that replaced it stopped before
    // dropping it: finish that now. If it is the committed one, the replacement was never
    // committed and the retired record is void. Lock order: logical, pending, retired, physical.
    let retired = SuiteFixtureLock::acquire_async(
        &scope.lock_suite,
        &format!("{}-retired", scope.logical_key),
    )
    .await;
    if let Some(old) = retired.load() {
        let committed = previous.as_ref().is_some_and(|previous| {
            previous.resource() == old.resource()
                && previous.container_identity() == old.container_identity()
        });
        if !committed && old.container_identity() == spec.container_identity {
            drop_owned_template(scope, old.resource(), spec, &cleanup).await;
        }
        retired.clear();
    }
    // A first build is recorded as pending too, so a cancelled first build is cleaned up by the
    // next call with another name. A same-name rebuild is not pending: the template it
    // replaces is the same database.
    if !pending_is_current
        && previous.as_ref().is_none_or(|previous| {
            previous.resource() != spec.resource
                || previous.container_identity() != spec.container_identity
        })
    {
        pending.publish(&SuiteFixtureState::new(
            spec.fixture,
            spec.container_identity,
            BUILDING_FINGERPRINT,
            spec.resource,
            spec.producer_version,
        ));
    }
    // Establish the new template first: a rename refused by the new name's owner must not have
    // dropped the old, still usable template. Physical locks are never nested, and renames of
    // one logical template serialize on its logical lock.
    let resource = ensure_template_locked_at(
        acquire_server_resource(&scope.lock_suite, &scope.server, spec.resource).await,
        Some(&exists),
        spec,
        TemplateFixtureActions {
            is_usable,
            build,
            cleanup: &cleanup,
        },
    )
    .await;
    // Record the old template as retired, then commit the new one, and only then drop the old
    // one. Whichever step an interruption hits, the next call finds either the old template
    // still committed (retired record void) or the new one committed with the old one still
    // retired (dropped then); neither template is ever lost track of.
    let replaced = previous.filter(|previous| {
        previous.resource() != spec.resource
            && previous.container_identity() == spec.container_identity
    });
    if let Some(replaced) = &replaced {
        retired.publish(replaced);
    }
    logical.publish(&SuiteFixtureState::new(
        spec.fixture,
        spec.container_identity,
        spec.fingerprint,
        &resource,
        spec.producer_version,
    ));
    pending.clear();
    if let Some(replaced) = replaced {
        drop_owned_template(scope, replaced.resource(), spec, &cleanup).await;
        retired.clear();
    }
    resource
}

/// Drops `resource` and its state only with positive proof that it is still owned by
/// `spec.fixture` on this server: without its own state another suite may have created a
/// database under that name.
#[cfg(any(
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls"
))]
async fn drop_owned_template<Cleanup, CleanupFut>(
    scope: &ServerTemplateScope,
    resource: &str,
    spec: TemplateFixtureSpec<'_>,
    cleanup: &Cleanup,
) where
    Cleanup: Fn(String) -> CleanupFut,
    CleanupFut: std::future::Future<Output = ()>,
{
    let lock = acquire_server_resource(&scope.lock_suite, &scope.server, resource).await;
    if lock.load().is_some_and(|state| {
        state.fixture() == spec.fixture && state.container_identity() == spec.container_identity
    }) {
        cleanup(resource.to_owned()).await;
        lock.clear();
    }
}

fn assert_valid_fixture_name(name: &str) {
    assert!(
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "suite fixture name must be non-empty ASCII alphanumeric, '-' or '_': {name:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::{SuiteFixtureLock, SuiteFixtureState, TemplateFixtureActions, TemplateFixtureSpec};
    use crate::suite::TestContainerSuite;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn fixture_state_round_trips_and_matches_contract() {
        let suite = TestContainerSuite::new("forge-fixture-state-test");
        let lock = SuiteFixtureLock::acquire(&suite, "postgres-template");
        lock.clear();

        let state = SuiteFixtureState::new(
            "postgres-template",
            "aster-test-forge-fixture-state-test-postgres",
            "migration-sha",
            "fixture_database",
            "asterdrive-0.4.0",
        );
        lock.publish(&state);

        let loaded = lock.load().expect("fixture state should load");
        assert_eq!(loaded, state);
        assert!(loaded.matches(
            "postgres-template",
            "aster-test-forge-fixture-state-test-postgres",
            "migration-sha",
            "asterdrive-0.4.0",
        ));
        assert!(!loaded.matches(
            "postgres-template",
            "aster-test-forge-fixture-state-test-postgres",
            "different-sha",
            "asterdrive-0.4.0",
        ));
        lock.clear();
    }

    #[test]
    fn fixture_lock_serializes_concurrent_publishers() {
        let suite = TestContainerSuite::new("forge-fixture-lock-test");
        let lock = SuiteFixtureLock::acquire(&suite, "schema-template");
        lock.clear();

        let (sender, receiver) = mpsc::channel();
        let suite_for_thread = suite.clone();
        let handle = std::thread::spawn(move || {
            let other = SuiteFixtureLock::acquire(&suite_for_thread, "schema-template");
            sender.send(()).expect("lock test receiver should exist");
            other.clear();
        });

        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
        drop(lock);
        receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("second publisher should acquire after first lock releases");
        handle
            .join()
            .expect("fixture lock test thread should finish");
    }

    #[test]
    fn fixture_lock_rejects_unsafe_names() {
        let suite = TestContainerSuite::new("forge-fixture-name-test");
        for name in ["", "has space", "../escape", "unicode-测试"] {
            assert!(
                std::panic::catch_unwind(|| SuiteFixtureLock::acquire(&suite, name)).is_err(),
                "fixture name {name:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn template_helper_reuses_matching_state_and_rebuilds_changed_fingerprint() {
        use super::ensure_template_locked;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let suite = TestContainerSuite::new("forge-template-helper-test");
        let fixture = format!("schema-template-{}", std::process::id());
        let lock = SuiteFixtureLock::acquire(&suite, &fixture);
        lock.clear();
        drop(lock);
        let builds = Arc::new(AtomicUsize::new(0));
        let cleanups = Arc::new(AtomicUsize::new(0));
        let first_builds = builds.clone();
        let first = ensure_template_locked(
            &suite,
            TemplateFixtureSpec {
                fixture: &fixture,
                resource: "template_a",
                container_identity: "container-a",
                fingerprint: "schema-v1",
                producer_version: "producer-v1",
            },
            TemplateFixtureActions {
                is_usable: |_| async { true },
                build: move || async move {
                    first_builds.fetch_add(1, Ordering::SeqCst);
                    "template_a".to_owned()
                },
                cleanup: |_| async {},
            },
        )
        .await;
        let second_builds = builds.clone();
        let reused = ensure_template_locked(
            &suite,
            TemplateFixtureSpec {
                fixture: &fixture,
                resource: "template_a",
                container_identity: "container-a",
                fingerprint: "schema-v1",
                producer_version: "producer-v1",
            },
            TemplateFixtureActions {
                is_usable: |_| async { true },
                build: move || async move {
                    second_builds.fetch_add(1, Ordering::SeqCst);
                    "unexpected".to_owned()
                },
                cleanup: |_| async {},
            },
        )
        .await;
        assert_eq!(first, "template_a");
        assert_eq!(reused, first);
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        let rebuild_count = builds.clone();
        let cleanup_count = cleanups.clone();
        let rebuilt = ensure_template_locked(
            &suite,
            TemplateFixtureSpec {
                fixture: &fixture,
                resource: "template_b",
                container_identity: "container-a",
                fingerprint: "schema-v2",
                producer_version: "producer-v1",
            },
            TemplateFixtureActions {
                is_usable: |_| async { true },
                build: move || async move {
                    rebuild_count.fetch_add(1, Ordering::SeqCst);
                    "template_b".to_owned()
                },
                cleanup: move |resource: String| {
                    assert!(["template_a", "template_b"].contains(&resource.as_str()));
                    cleanup_count.fetch_add(1, Ordering::SeqCst);
                    async {}
                },
            },
        )
        .await;
        assert_eq!(rebuilt, "template_b");
        assert_eq!(cleanups.load(Ordering::SeqCst), 2);
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        SuiteFixtureLock::acquire(&suite, &fixture).clear();
    }
    #[tokio::test]
    async fn reservation_refuses_unverifiable_or_unowned_databases_before_any_cleanup() {
        use super::ensure_template_locked_at;
        use futures::FutureExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let suite = TestContainerSuite::new("forge-template-reservation-test");
        let key = format!("reserved-{}", std::process::id());
        SuiteFixtureLock::acquire(&suite, &key).clear();
        let spec = TemplateFixtureSpec {
            fixture: "suite-a/template",
            resource: "candidate",
            container_identity: "server-1",
            fingerprint: "v1",
            producer_version: "v1",
        };
        let cleanups = AtomicUsize::new(0);
        let attempt = |exists: Result<bool, String>| {
            let cleanups = &cleanups;
            let suite = &suite;
            let key = key.clone();
            async move {
                let check = move |_: String| std::future::ready(exists.clone());
                ensure_template_locked_at(
                    SuiteFixtureLock::acquire_async(suite, &key).await,
                    Some(&check),
                    spec,
                    TemplateFixtureActions {
                        is_usable: |_| async { true },
                        build: || async { "candidate".to_owned() },
                        cleanup: |_| {
                            cleanups.fetch_add(1, Ordering::SeqCst);
                            async {}
                        },
                    },
                )
                .await
            }
        };

        // A failed existence check is not "absent", and an unowned database is not ours.
        for outcome in [Err("connection refused".to_owned()), Ok(true)] {
            let result = std::panic::AssertUnwindSafe(attempt(outcome))
                .catch_unwind()
                .await;
            assert!(result.is_err());
            assert_eq!(cleanups.load(Ordering::SeqCst), 0, "nothing may be dropped");
        }

        // An absent database is built.
        assert_eq!(attempt(Ok(false)).await, "candidate");
        SuiteFixtureLock::acquire(&suite, &key).clear();
    }

    #[tokio::test]
    async fn retry_from_a_building_reservation_skips_the_existence_check() {
        use super::ensure_template_locked_at;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let suite = TestContainerSuite::new("forge-template-reservation-retry");
        let key = format!("reserved-retry-{}", std::process::id());
        SuiteFixtureLock::acquire(&suite, &key).clear();
        let spec = TemplateFixtureSpec {
            fixture: "suite-a/template",
            resource: "candidate",
            container_identity: "server-1",
            fingerprint: "v1",
            producer_version: "v1",
        };
        // First build: absent database, reservation published, then cancelled once the build
        // callback has started (so the reservation provably exists).
        let absent = |_: String| std::future::ready(Ok(false));
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let first = ensure_template_locked_at(
            SuiteFixtureLock::acquire_async(&suite, &key).await,
            Some(&absent),
            spec,
            TemplateFixtureActions {
                is_usable: |_| async { true },
                build: move || async move {
                    signal.notify_one();
                    std::future::pending::<String>().await
                },
                cleanup: |_| async {},
            },
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = first => panic!("the first build never completes"),
                () = started.notified() => {}
            }
        })
        .await
        .expect("the first build should start");

        // The retry owns the reservation: it must not consult existence, and it must clean up
        // the half-built database before building again.
        let checks = AtomicUsize::new(0);
        let cleanups = AtomicUsize::new(0);
        let must_not_check = |_: String| {
            checks.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(true))
        };
        let built = ensure_template_locked_at(
            SuiteFixtureLock::acquire_async(&suite, &key).await,
            Some(&must_not_check),
            spec,
            TemplateFixtureActions {
                is_usable: |_| async { true },
                build: || async {
                    // The half-built database must be gone before the rebuild starts.
                    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
                    "candidate".to_owned()
                },
                cleanup: |_| {
                    cleanups.fetch_add(1, Ordering::SeqCst);
                    async {}
                },
            },
        )
        .await;
        assert_eq!(built, "candidate");
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        assert_eq!(cleanups.load(Ordering::SeqCst), 1);
        SuiteFixtureLock::acquire(&suite, &key).clear();
    }

    #[cfg(any(
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    #[tokio::test]
    async fn per_name_locks_share_a_bounded_set_of_lock_files() {
        use super::{SERVER_RESOURCE_LOCK_SHARDS, acquire_server_resource};
        let suite = TestContainerSuite::new("forge-server-resource-shards");
        let server = format!(
            "shards-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let lock_files = || {
            std::fs::read_dir(suite.fixture_lock_path("probe").parent().unwrap())
                .unwrap()
                .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
                .filter(|name| {
                    name.contains(&server)
                        && std::path::Path::new(name)
                            .extension()
                            .is_some_and(|extension| extension == "lock")
                })
                .collect::<Vec<_>>()
        };

        let names = (0..300)
            .map(|index| format!("db_{index}"))
            .collect::<Vec<_>>();
        for name in &names {
            drop(acquire_server_resource(&suite, &server, name).await);
        }
        let created = lock_files();
        assert!(
            !created.is_empty()
                && created.len() <= usize::try_from(SERVER_RESOURCE_LOCK_SHARDS).unwrap(),
            "300 names must share at most {SERVER_RESOURCE_LOCK_SHARDS} lock files: {}",
            created.len()
        );

        // Ownership state stays per name even when two names share a shard.
        let first = acquire_server_resource(&suite, &server, &names[0]).await;
        first.publish(&SuiteFixtureState::new(
            "owner", "server", "v1", &names[0], "v1",
        ));
        drop(first);
        for name in &names[1..] {
            assert!(
                acquire_server_resource(&suite, &server, name)
                    .await
                    .load()
                    .is_none()
            );
        }
        let first = acquire_server_resource(&suite, &server, &names[0]).await;
        assert_eq!(first.load().unwrap().resource(), names[0]);
        first.clear();
        for file in created {
            let _ = std::fs::remove_file(suite.fixture_lock_path("probe").with_file_name(file));
        }
    }

    #[cfg(any(
        feature = "postgres",
        feature = "postgres-native-tls",
        feature = "mysql",
        feature = "mysql-native-tls"
    ))]
    #[tokio::test]
    async fn rename_commits_the_new_template_before_dropping_the_old() {
        use super::{SchemaFixtureSpec, ServerTemplateScope, ensure_server_template};
        use futures::FutureExt;
        use std::sync::Mutex;
        let suite = TestContainerSuite::new("forge-template-rename-commit");
        // Unique per run: state left by an aborted earlier run (with a reused PID) must not
        // be picked up.
        let server = format!(
            "rename-commit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let schema = SchemaFixtureSpec {
            fixture: "template",
            resource: "a",
            fingerprint: "v1",
            producer_version: "v1",
        };
        let scope = ServerTemplateScope::new(&suite, &server, &schema);
        let spec = |resource| TemplateFixtureSpec {
            fixture: &scope.owner,
            resource,
            container_identity: "server-1",
            fingerprint: "v1",
            producer_version: "v1",
        };
        let built = Mutex::new(Vec::new());
        let cleaned = Mutex::new(Vec::new());
        // `c` exists without ownership state: a rename to it is refused.
        let exists = |name: String| std::future::ready(Ok::<bool, String>(name == "c"));
        let call = |resource: &'static str, fail_dropping: Option<&'static str>| {
            let (built, cleaned) = (&built, &cleaned);
            ensure_server_template(
                &scope,
                spec(resource),
                TemplateFixtureActions {
                    is_usable: |_| async { true },
                    build: move || async move {
                        built.lock().unwrap().push(resource);
                        resource.to_owned()
                    },
                    cleanup: move |name: String| {
                        // Simulates a cancellation while the old template is being dropped.
                        assert_ne!(Some(name.as_str()), fail_dropping, "interrupted drop");
                        cleaned.lock().unwrap().push(name);
                        async {}
                    },
                },
                exists,
            )
        };

        assert_eq!(call("a", None).await, "a");
        cleaned.lock().unwrap().clear();
        // An interruption after `a` was retired but before its replacement was committed
        // leaves `a` committed: the retired record is void and `a` is not dropped.
        SuiteFixtureLock::acquire_async(
            &scope.lock_suite,
            &format!("{}-retired", scope.logical_key),
        )
        .await
        .publish(&SuiteFixtureState::new(
            &scope.owner,
            "server-1",
            "v1",
            "a",
            "v1",
        ));
        assert_eq!(call("a", None).await, "a");
        assert!(
            cleaned.lock().unwrap().is_empty(),
            "the committed `a` is kept"
        );
        assert!(
            SuiteFixtureLock::acquire_async(
                &scope.lock_suite,
                &format!("{}-retired", scope.logical_key)
            )
            .await
            .load()
            .is_none()
        );
        let interrupted = std::panic::AssertUnwindSafe(call("b", Some("a")))
            .catch_unwind()
            .await;
        assert!(interrupted.is_err());
        cleaned.lock().unwrap().clear();

        // `b` is committed even though dropping `a` was interrupted. A later rename to `c`
        // finishes dropping `a`, and when `c` is refused, the committed `b` is still intact
        // (it was never mistaken for an abandoned target).
        let refused = std::panic::AssertUnwindSafe(call("c", None))
            .catch_unwind()
            .await;
        assert!(refused.is_err(), "the rename to an unowned `c` is refused");
        assert_eq!(*built.lock().unwrap(), vec!["a", "b"]);
        let cleaned = cleaned.lock().unwrap().clone();
        assert!(
            cleaned.contains(&"a".to_owned()),
            "the old template is dropped: {cleaned:?}"
        );
        assert!(
            !cleaned.contains(&"b".to_owned()),
            "the committed template survives: {cleaned:?}"
        );
    }

    #[tokio::test]
    async fn cancelled_template_build_never_publishes_partial_state() {
        use super::ensure_template_locked;
        let suite = TestContainerSuite::new("forge-template-cancel-test");
        let fixture = format!("cancelled-template-{}", std::process::id());
        SuiteFixtureLock::acquire(&suite, &fixture).clear();
        let spec = || TemplateFixtureSpec {
            fixture: &fixture,
            resource: "candidate",
            container_identity: "container",
            fingerprint: "v1",
            producer_version: "v1",
        };
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = entered.clone();
        {
            let attempt = ensure_template_locked(
                &suite,
                spec(),
                TemplateFixtureActions {
                    is_usable: |_| async { true },
                    cleanup: |_| async {},
                    build: || async {
                        signal.notify_one();
                        std::future::pending::<String>().await
                    },
                },
            );
            tokio::pin!(attempt);
            tokio::select! {
                () = entered.notified() => {},
                _ = &mut attempt => panic!("pending builder unexpectedly completed"),
            }
            // Dropping the future releases the fixture lock without publishing state.
        }
        assert!(SuiteFixtureLock::acquire(&suite, &fixture).load().is_none());
        let rebuilt = ensure_template_locked(
            &suite,
            spec(),
            TemplateFixtureActions {
                is_usable: |_| async { true },
                cleanup: |resource: String| async move {
                    assert_eq!(resource, "candidate");
                },
                build: || async { "candidate".to_owned() },
            },
        )
        .await;
        assert_eq!(rebuilt, "candidate");
        SuiteFixtureLock::acquire(&suite, &fixture).clear();
    }
    #[test]
    fn async_lock_wait_leaves_the_only_blocking_thread_available() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let suite = TestContainerSuite::new("forge-lock-pool-test");
            let fixture = format!("one-thread-{}", std::process::id());
            let lock = SuiteFixtureLock::acquire(&suite, &fixture);
            let waiter_suite = suite.clone();
            let waiter_fixture = fixture.clone();
            let waiter = tokio::spawn(async move {
                SuiteFixtureLock::acquire_async(&waiter_suite, &waiter_fixture).await
            });
            // Let the waiter attempt the held OS lock before submitting build-like file work.
            tokio::time::sleep(Duration::from_millis(30)).await;
            let directory = crate::temp::TestTempDir::new("fixture-blocking-pool");
            tokio::time::timeout(
                Duration::from_secs(2),
                tokio::fs::write(directory.join("build"), b"data"),
            )
            .await
            .unwrap()
            .unwrap();
            drop(lock);
            let acquired = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .unwrap()
                .unwrap();
            drop(acquired);
        });
    }
}
