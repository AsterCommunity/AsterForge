//! Backend-neutral parts of the shared database services: the pinned admin session, per-test
//! database guards, reclamation of leftovers, and the template build and use protocol. The
//! `postgres` and `mysql` modules implement [`Backend`] for what differs (SQL dialect, server
//! locks, publication).
//!
//! # Reclaim protocol, version 1 (frozen)
//!
//! Test processes of different Forge versions share one database server, so the server-side
//! lock names are a contract between versions, not an implementation detail: a process decides
//! whether it may drop another process's template from these locks alone. They are frozen:
//!
//! | Lock | `PostgreSQL` | `MySQL` |
//! | --- | --- | --- |
//! | family build lock | `pg_advisory_lock(k("build:" + family))` | `GET_LOCK('ftb_' + h(family))` |
//! | template in-use lock | shared advisory lock on `k("use:" + template)` (`pg_try_advisory_lock_shared`) | `GET_LOCK('ftu_' + h(template) + '_' + <12 hex per keeper session>, 0)` |
//!
//! `h(s)` is the 16-hex FNV-1a-64 of `s`; `k(s)` is FNV-1a-64 of [`LOCK_NAMESPACE`] then `s`
//! (each part followed by `0xff`), shifted right by one bit to stay a positive `bigint`.
//! Template and per-test database names are frozen the same way (see the `template` and
//! `resource` modules). Changing any of them requires a new protocol version that keeps honouring
//! the old locks for as long as older Forge versions may run against the same server.

use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
    TryGetable, Value,
};

use crate::database::connect_with_retry;
use crate::docker::{Fnv64, unix_now};
use crate::inuse::{self, UseLock};
use crate::resource::{
    Ownership, blocking_cleanup, is_stale, max_age, new_test_database_name, reclaim_age,
    test_database_created_at,
};
use crate::template::{ParsedTemplate, TemplateNames, parse_template_name};

/// Namespace of `PostgreSQL` advisory-lock keys (protocol version 1, frozen).
#[cfg(feature = "postgres-core")]
pub(crate) const LOCK_NAMESPACE: &str = "forge-test-template-lock";
/// How long a guard's `Drop` waits for its database to be dropped.
const DROP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the admin session retries connecting while the server starts.
const CONNECT_DEADLINE: Duration = Duration::from_mins(2);

/// What differs between the database servers.
pub(crate) trait Backend: Sized + Send + Sync + 'static {
    /// Human name, for messages.
    const NAME: &'static str;
    /// SQL dialect.
    const SQL: DatabaseBackend;
    /// Backend tag mixed into template fingerprints.
    const TEMPLATE_BACKEND: &'static str;
    /// Query listing database names matching one `LIKE` pattern parameter.
    const LIST_DATABASES: &'static str;

    /// Quotes an identifier.
    fn quote(identifier: &str) -> String;

    /// Drops database `name` now, ending the sessions that use it.
    fn drop_database(
        admin: &Admin<Self>,
        name: &str,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Takes the family build lock, waiting a bounded time; panics naming the holder.
    fn lock_family(admin: &Admin<Self>, family: &str) -> impl Future<Output = ()> + Send;

    /// Takes the family build lock if it is free.
    fn try_lock_family(admin: &Admin<Self>, family: &str) -> impl Future<Output = bool> + Send;

    /// Releases the family build lock.
    fn unlock_family(admin: &Admin<Self>, family: &str) -> impl Future<Output = ()> + Send;

    /// Whether this session (not merely some session) holds the family build lock. The pinned
    /// connection is replaced if it fails, and the lock dies with the old session.
    fn holds_family(admin: &Admin<Self>, family: &str) -> impl Future<Output = bool> + Send;

    /// Whether a template database of the family is published (otherwise, under the family
    /// lock, it belongs to a dead builder).
    fn is_published(
        admin: &Admin<Self>,
        name: &str,
        parsed: &ParsedTemplate,
    ) -> impl Future<Output = bool> + Send;

    /// Whether a live process holds `template` in use. Called under the template's family lock,
    /// which every process takes before its in-use lock, so the answer cannot change meanwhile.
    fn in_use(admin: &Admin<Self>, template: &str) -> impl Future<Output = bool> + Send;

    /// The in-use lock this process holds on `template` for the rest of its life.
    fn use_lock(admin_url: &str, template: &str) -> UseLock;

    /// With the family lock held: creates the database a build of the family created at `now`
    /// runs in, unpublished.
    fn begin_build(
        admin: &Admin<Self>,
        names: &TemplateNames,
        now: u64,
    ) -> impl Future<Output = UnpublishedBuild> + Send;

    /// With the family lock held: publishes a finished build. Returns the published name.
    fn publish(admin: &Admin<Self>, build: UnpublishedBuild)
    -> impl Future<Output = String> + Send;
}

/// A template build that exists on the server but is not published: only [`Backend::publish`]
/// turns it into a template.
#[derive(Debug)]
#[must_use = "an unpublished build is dropped as dead by the next builder"]
pub(crate) struct UnpublishedBuild {
    /// The database the build runs in.
    pub(crate) database: String,
    /// The name the template has once published (the same database on `MySQL`).
    pub(crate) published: String,
}

/// A family build lock taken by an [`Admin`] session. Only [`Admin::unlock_family`] ends it;
/// [`Admin::assert_still_locked`] proves the session still holds it before anything destructive.
#[derive(Debug)]
#[must_use = "a family lock must be released with Admin::unlock_family"]
pub(crate) struct FamilyLock {
    family: String,
}

/// One pinned server session: a single-connection pool the pool never recycles (no idle
/// timeout, no maximum lifetime, no pre-acquire test), so session-level locks live exactly as
/// long as this value.
#[derive(Debug)]
pub(crate) struct Admin<B> {
    connection: DatabaseConnection,
    backend: PhantomData<B>,
}

impl<B: Backend> Admin<B> {
    fn options(url: &str) -> ConnectOptions {
        let mut options = ConnectOptions::new(url);
        options
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .test_before_acquire(false)
            .sqlx_logging(false);
        options
    }

    /// Connects, retrying while the server starts.
    pub(crate) async fn connect(url: &str) -> Self {
        let deadline = tokio::time::Instant::now() + CONNECT_DEADLINE;
        loop {
            match Database::connect(Self::options(url)).await {
                Ok(connection) => {
                    return Self {
                        connection,
                        backend: PhantomData,
                    };
                }
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    panic!(
                        "{} test server did not accept a connection: {error}",
                        B::NAME
                    )
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        }
    }

    /// Connects once, for paths that must not panic (guard `Drop`).
    pub(crate) async fn try_connect(url: &str) -> Result<Self, String> {
        Database::connect(Self::options(url))
            .await
            .map(|connection| Self {
                connection,
                backend: PhantomData,
            })
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn try_execute(&self, sql: &str) -> Result<(), String> {
        self.connection
            .execute_unprepared(sql)
            .await
            .map(|_| ())
            .map_err(|error| format!("{} statement failed ({sql}): {error}", B::NAME))
    }

    pub(crate) async fn execute(&self, sql: &str) {
        self.try_execute(sql)
            .await
            .unwrap_or_else(|error| panic!("{error}"));
    }

    /// First column of the first row; `None` for no row or SQL `NULL`.
    pub(crate) async fn scalar<T: TryGetable>(&self, sql: &str, values: Vec<Value>) -> Option<T> {
        self.value_at(sql, values, 0).await
    }

    /// Column `index` of the first row; `None` for no row or SQL `NULL`.
    pub(crate) async fn value_at<T: TryGetable>(
        &self,
        sql: &str,
        values: Vec<Value>,
        index: usize,
    ) -> Option<T> {
        self.connection
            .query_one_raw(Statement::from_sql_and_values(B::SQL, sql, values))
            .await
            .unwrap_or_else(|error| panic!("{} query failed ({sql}): {error}", B::NAME))
            .and_then(|row| {
                row.try_get_by_index::<Option<T>>(index)
                    .unwrap_or_else(|error| panic!("{} query result ({sql}): {error}", B::NAME))
            })
    }

    /// First column of every row; `Err` for a failed query or an undecodable value.
    pub(crate) async fn try_column<T: TryGetable>(
        &self,
        sql: &str,
        values: Vec<Value>,
    ) -> Result<Vec<T>, String> {
        self.connection
            .query_all_raw(Statement::from_sql_and_values(B::SQL, sql, values))
            .await
            .map_err(|error| format!("{} query failed ({sql}): {error}", B::NAME))?
            .iter()
            .map(|row| {
                row.try_get_by_index::<T>(0)
                    .map_err(|error| format!("{} query result ({sql}): {error}", B::NAME))
            })
            .collect()
    }

    /// First column of every row.
    pub(crate) async fn column<T: TryGetable>(&self, sql: &str, values: Vec<Value>) -> Vec<T> {
        self.try_column(sql, values)
            .await
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Database names matching a `LIKE` pattern.
    pub(crate) async fn database_names(&self, like: &str) -> Vec<String> {
        self.column(B::LIST_DATABASES, vec![like.into()]).await
    }

    /// Database names starting with a literal prefix.
    pub(crate) async fn databases_with_prefix(&self, prefix: &str) -> Vec<String> {
        self.database_names(&format!("{}%", like_escape(prefix)))
            .await
    }

    /// Takes the family build lock, waiting a bounded time.
    pub(crate) async fn lock_family(&self, family: &str) -> FamilyLock {
        B::lock_family(self, family).await;
        FamilyLock {
            family: family.to_owned(),
        }
    }

    /// Takes the family build lock if it is free.
    async fn try_lock_family(&self, family: &str) -> Option<FamilyLock> {
        B::try_lock_family(self, family).await.then(|| FamilyLock {
            family: family.to_owned(),
        })
    }

    pub(crate) async fn unlock_family(&self, lock: FamilyLock) {
        B::unlock_family(self, &lock.family).await;
    }

    /// Panics unless this session still holds `lock`: when the pinned connection failed and was
    /// replaced, the lock died with it and another process may own the family now, so nothing
    /// may be dropped or published.
    async fn assert_still_locked(&self, lock: &FamilyLock) {
        assert!(
            B::holds_family(self, &lock.family).await,
            "the {} session lost the template build lock of {} (its connection was replaced); \
             not dropping or publishing anything",
            B::NAME,
            lock.family
        );
    }

    pub(crate) async fn close(self) {
        self.connection.close().await.unwrap_or_else(|error| {
            panic!("failed to close the {} admin connection: {error}", B::NAME)
        });
    }
}

/// A per-test database owned by its guard: dropped by [`Self::cleanup`] or, failing that, by
/// `Drop` on a separate thread with a timeout.
#[derive(Debug)]
pub(crate) struct DatabaseGuard<B: Backend> {
    name: String,
    url: String,
    admin_url: String,
    ownership: Ownership,
    backend: PhantomData<B>,
}

impl<B: Backend> DatabaseGuard<B> {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) async fn cleanup(mut self) {
        // Released only after the drop succeeded: cancelled or failed, `Drop` still drops it.
        drop_database_detached::<B>(&self.admin_url, &self.name)
            .await
            .unwrap_or_else(|error| panic!("failed to drop test database {}: {error}", self.name));
        self.ownership = Ownership::Released;
    }
}

impl<B: Backend> Drop for DatabaseGuard<B> {
    fn drop(&mut self) {
        if self.ownership == Ownership::Released {
            return;
        }
        let admin_url = self.admin_url.clone();
        let name = self.name.clone();
        blocking_cleanup(
            &format!("{} test database {name}", B::NAME),
            DROP_TIMEOUT,
            async move { drop_database_detached::<B>(&admin_url, &name).await },
        );
    }
}

async fn drop_database_detached<B: Backend>(admin_url: &str, name: &str) -> Result<(), String> {
    let admin = Admin::<B>::try_connect(admin_url).await?;
    let dropped = B::drop_database(&admin, name).await;
    let closed = admin
        .connection
        .close()
        .await
        .map_err(|error| error.to_string());
    dropped.and(closed)
}

/// A guard for a fresh per-test database name, before the database exists: created first, so a
/// cancelled or failed create still cleans up. `url_for` builds the URL tests connect with.
pub(crate) fn new_guard<B: Backend>(
    admin_url: &str,
    url_for: impl FnOnce(&str) -> String,
) -> DatabaseGuard<B> {
    let name = new_test_database_name();
    DatabaseGuard {
        url: url_for(&name),
        admin_url: admin_url.to_owned(),
        name,
        ownership: Ownership::Owned,
        backend: PhantomData,
    }
}

/// Creates an empty per-test database.
pub(crate) async fn create_database<B: Backend>(
    admin_url: &str,
    url_for: impl FnOnce(&str) -> String,
) -> DatabaseGuard<B> {
    let guard = new_guard::<B>(admin_url, url_for);
    let admin = Admin::<B>::connect(admin_url).await;
    admin
        .execute(&format!("CREATE DATABASE {}", B::quote(&guard.name)))
        .await;
    admin.close().await;
    guard
}

/// Drops per-test databases (exact `forge_t_<time>_<random>` names only) older than `max_age`,
/// which is never shorter than [`crate::resource::MIN_MAX_AGE`]. Returns the dropped names.
pub(crate) async fn reclaim_test_databases<B: Backend>(
    admin_url: &str,
    max_age: Duration,
) -> Vec<String> {
    let max_age = reclaim_age(max_age);
    let admin = Admin::<B>::connect(admin_url).await;
    let now = unix_now();
    let mut dropped = Vec::new();
    for name in admin.database_names("forge\\_t\\_%").await {
        if test_database_created_at(&name).is_some_and(|created| is_stale(created, now, max_age)) {
            B::drop_database(&admin, &name)
                .await
                .unwrap_or_else(|error| panic!("{error}"));
            dropped.push(name);
        }
    }
    admin.close().await;
    dropped
}

/// Returns the published template of `names`, building it first if no process has; holds it in
/// use for the rest of the process; then sweeps the product's stale templates.
pub(crate) async fn acquire_template<B, F, Fut>(
    admin_url: &str,
    names: &TemplateNames,
    build: F,
) -> String
where
    B: Backend,
    F: FnOnce(DatabaseConnection) -> Fut,
    Fut: Future<Output = ()>,
{
    let admin = Admin::<B>::connect(admin_url).await;
    let lock = admin.lock_family(&names.family).await;
    let name = publish_under_lock(&admin, &lock, admin_url, names, build, unix_now()).await;
    // Taken before the family lock is released, so no sweep sees the template unused.
    inuse::hold(B::use_lock(admin_url, &name)).await;
    admin.unlock_family(lock).await;
    admin.close().await;
    sweep_stale_templates::<B>(admin_url, &names.product_prefix, &names.family, max_age()).await;
    name
}

/// With the family lock held: drops the family's dead builds and returns its newest published
/// template, building one created at `now` when there is none.
pub(crate) async fn publish_under_lock<B, F, Fut>(
    admin: &Admin<B>,
    lock: &FamilyLock,
    admin_url: &str,
    names: &TemplateNames,
    build: F,
    now: u64,
) -> String
where
    B: Backend,
    F: FnOnce(DatabaseConnection) -> Fut,
    Fut: Future<Output = ()>,
{
    debug_assert_eq!(lock.family, names.family);
    let mut newest: Option<(u64, String)> = None;
    for name in admin.databases_with_prefix(&names.product_prefix).await {
        let Some(parsed) = parse_template_name(&names.product_prefix, &name) else {
            continue;
        };
        if parsed.family != names.family {
            continue;
        }
        if !B::is_published(admin, &name, &parsed).await {
            admin.assert_still_locked(lock).await;
            B::drop_database(admin, &name)
                .await
                .unwrap_or_else(|error| panic!("{error}"));
        } else if newest
            .as_ref()
            .is_none_or(|(created, _)| parsed.created > *created)
        {
            newest = Some((parsed.created, name));
        }
    }
    if let Some((_, name)) = newest {
        return name;
    }
    crate::pause::point(&format!("template.build_locked:{}", names.family)).await;
    let unpublished = B::begin_build(admin, names, now).await;
    let connection =
        connect_with_retry(&database_url(admin_url, &unpublished.database), B::NAME).await;
    build(connection.clone()).await;
    connection
        .close()
        .await
        .expect("template build connection should close");
    crate::pause::point(&format!("template.before_publish:{}", names.family)).await;
    admin.assert_still_locked(lock).await;
    B::publish(admin, unpublished).await
}

/// Sweeps templates of the product other than the `keep` family, deciding from the name and the
/// server locks only, each under its family lock: an unpublished one belongs to a dead builder;
/// a published one is dropped when its name is older than `max_age` and no process holds it in
/// use.
async fn sweep_stale_templates<B: Backend>(
    admin_url: &str,
    product_prefix: &str,
    keep: &str,
    max_age: Duration,
) {
    let admin = Admin::<B>::connect(admin_url).await;
    let now = unix_now();
    for name in admin.databases_with_prefix(product_prefix).await {
        let Some(parsed) = parse_template_name(product_prefix, &name) else {
            continue;
        };
        if parsed.family == keep {
            continue;
        }
        let Some(lock) = admin.try_lock_family(&parsed.family).await else {
            continue;
        };
        let reclaim = !B::is_published(&admin, &name, &parsed).await
            || (is_stale(parsed.created, now, max_age) && !B::in_use(&admin, &name).await);
        if reclaim {
            admin.assert_still_locked(&lock).await;
            B::drop_database(&admin, &name)
                .await
                .unwrap_or_else(|error| panic!("{error}"));
            tracing::info!(template = %name, "dropped stale test template");
        }
        admin.unlock_family(lock).await;
    }
    admin.close().await;
}

/// Escapes `LIKE` wildcards in a literal prefix.
fn like_escape(literal: &str) -> String {
    literal
        .replace('\\', "\\\\")
        .replace('_', "\\_")
        .replace('%', "\\%")
}

/// The URL of database `name` on the server of `url` (same credentials).
pub(crate) fn database_url(url: &str, name: &str) -> String {
    url.rsplit_once('/')
        .map_or_else(|| url.to_owned(), |(base, _)| format!("{base}/{name}"))
}

/// `PostgreSQL` advisory-lock key of a lock name (protocol version 1, frozen).
#[cfg(feature = "postgres-core")]
pub(crate) fn advisory_key(lock: &str) -> i64 {
    let mut hash = Fnv64::new();
    hash.write(LOCK_NAMESPACE);
    hash.write(lock);
    i64::try_from(hash.finish() >> 1).unwrap_or(i64::MAX)
}

/// 16-hex FNV-1a-64 of a name, for `MySQL` lock names (protocol version 1, frozen).
#[cfg(feature = "mysql-core")]
pub(crate) fn short_hash(name: &str) -> String {
    let mut hash = Fnv64::new();
    hash.write(name);
    format!("{:016x}", hash.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_prefixes_match_literally() {
        assert_eq!(like_escape("a_b%c\\"), "a\\_b\\%c\\\\");
        assert_eq!(
            database_url("postgres://u:p@127.0.0.1:5432/postgres", "x"),
            "postgres://u:p@127.0.0.1:5432/x"
        );
    }

    /// The lock derivations are a contract between Forge versions sharing a server: these
    /// values must never change (see the module docs).
    #[cfg(feature = "postgres-core")]
    #[test]
    fn postgres_lock_keys_are_frozen() {
        assert_eq!(
            advisory_key("build:asterdrive_tpl_0123456789abcdef"),
            0x3887_ba64_dbca_b2b1
        );
        assert_eq!(
            advisory_key("use:asterdrive_tpl_0123456789abcdef_1700000000"),
            0x4757_d259_92b0_763d
        );
    }

    #[cfg(feature = "mysql-core")]
    #[test]
    fn mysql_lock_names_are_frozen() {
        assert_eq!(
            short_hash("asterdrive_tpl_0123456789abcdef"),
            "0e7d0eebd32cd2d9"
        );
    }
}
