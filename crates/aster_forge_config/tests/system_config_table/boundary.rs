//! The write boundary: verbatim writes, validation, transactions, audit redaction and notifications.
#![expect(
    clippy::map_err_ignore,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// The product's audit table, with a `CHECK` the audit-failure case violates and, where the
/// backend has deferred constraints, a foreign key checked only at commit.
async fn create_product_audit(db: &DatabaseConnection) {
    let deferred = match db.get_database_backend() {
        DatabaseBackend::MySql => "",
        _ => " DEFERRABLE INITIALLY DEFERRED",
    };
    let action = match db.get_database_backend() {
        DatabaseBackend::MySql => "VARCHAR(32)",
        _ => "TEXT",
    };
    db.execute_sql("CREATE TABLE audit_actors (id BIGINT PRIMARY KEY)")
        .await
        .expect("audit actors");
    db.execute_sql(&format!(
        "CREATE TABLE product_audit (
            config_key TEXT NOT NULL,
            action {action} NOT NULL CHECK (action = 'config.write'),
            value TEXT NOT NULL,
            actor BIGINT,
            FOREIGN KEY (actor) REFERENCES audit_actors (id){deferred}
        )"
    ))
    .await
    .expect("product audit");
}

/// Removes what a previous write-boundary scenario left: its rows, the product's audit tables
/// and the update trigger.
async fn reset_write_boundary(db: &DatabaseConnection) {
    let statements: &[&str] = match db.get_database_backend() {
        DatabaseBackend::Postgres => &[
            "DROP TRIGGER IF EXISTS reject_write ON aster_forge_system_config",
            "DROP FUNCTION IF EXISTS reject_write()",
        ],
        _ => &["DROP TRIGGER IF EXISTS reject_write"],
    };
    for statement in statements.iter().chain(&[
        "DROP TABLE IF EXISTS product_audit",
        "DROP TABLE IF EXISTS audit_actors",
        "DELETE FROM aster_forge_system_config",
    ]) {
        // `MySQL`'s `DROP TRIGGER` is outside the prepared-statement protocol.
        db.execute_unprepared_sql(statement, None)
            .await
            .expect("reset");
    }
}

/// Makes every update of the config table fail.
async fn reject_updates(db: &DatabaseConnection) {
    let statements: &[&str] = match db.get_database_backend() {
        // Only value updates fail: SQLite's lock (`UPDATE … SET key = key`) still succeeds, so the
        // failure is the store's value write.
        DatabaseBackend::Sqlite => &[
            "CREATE TRIGGER reject_write BEFORE UPDATE OF value ON aster_forge_system_config \
             BEGIN SELECT RAISE(ABORT, 'write rejected'); END",
        ],
        DatabaseBackend::Postgres => &[
            "CREATE FUNCTION reject_write() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'write rejected'; END $$ LANGUAGE plpgsql",
            "CREATE TRIGGER reject_write BEFORE UPDATE OF value ON aster_forge_system_config \
             FOR EACH ROW EXECUTE FUNCTION reject_write()",
        ],
        _ => &[
            "CREATE TRIGGER reject_write BEFORE UPDATE ON aster_forge_system_config \
             FOR EACH ROW BEGIN IF NOT (NEW.value <=> OLD.value) THEN \
             SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'write rejected'; END IF; END",
        ],
    };
    for statement in statements {
        // `MySQL`'s `CREATE TRIGGER` is outside the prepared-statement protocol.
        db.execute_unprepared_sql(statement, None)
            .await
            .expect("reject updates");
    }
}

#[derive(Debug, thiserror::Error)]
enum WriteError {
    #[error("the value is invalid")]
    Core(#[from] ConfigCoreError),
    #[error("the config store failed")]
    Store(#[from] SystemConfigStoreError),
    #[error("the transaction failed")]
    Database(#[from] DbError),
    #[error("preparing the write failed")]
    Prepare,
    #[error("audit failed")]
    Audit,
}

/// What the write registry makes of `value` under `key` through the one write entry, with
/// `enabled` on for the dependency validator.
fn write_value(key: &str, value: &str) -> StorageValue {
    let enabled = WRITE_REGISTRY.lookup(std::collections::HashMap::from([(
        "enabled".to_owned(),
        "true".to_owned(),
    )]));
    WRITE_REGISTRY
        .value_to_storage_for_key(&enabled, key, &ConfigValue::from(value))
        .expect("the write registry takes the value")
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    None,
    Prepare,
    Audit,
    Commit,
}

/// The runtime id of the instance that writes in these tests.
fn writer() -> aster_forge_utils::id::RuntimeId {
    static WRITER: std::sync::LazyLock<aster_forge_utils::id::RuntimeId> =
        std::sync::LazyLock::new(aster_forge_utils::id::RuntimeId::generate);
    WRITER.clone()
}

/// The write-boundary state on a migrated database: a fresh table with seeded rows, the product's
/// audit table and a runtime snapshot of the rows.
struct WriteFixture<'a> {
    db: &'a DatabaseConnection,
    store: &'a SystemConfigStore,
    runtime: std::sync::Arc<SyncRuntimeConfig<WriteRegistry>>,
}

impl<'a> WriteFixture<'a> {
    async fn new(db: &'a DatabaseConnection, store: &'a SystemConfigStore) -> Self {
        reset_write_boundary(db).await;
        create_product_audit(db).await;
        // `ttl` and `restart_ttl` have a dependency validator requiring `enabled` in the stored
        // rows, so seed it first: every upsert re-checks against the transaction's rows.
        for (key, value) in [("enabled", "true"), ("ttl", "5"), ("restart_ttl", "5")] {
            store
                .upsert(upsert(&write_value(key, value)))
                .await
                .expect("seed");
        }
        let runtime =
            SyncRuntimeConfig::load_at_startup(store.list_all().await.expect("list")).into_config();
        Self { db, store, runtime }
    }

    fn db(&self) -> &DatabaseConnection {
        self.db
    }

    async fn audit_values(&self) -> Vec<String> {
        let mut values = self
            .db()
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT value FROM product_audit",
            ))
            .await
            .expect("audit rows")
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).expect("value"))
            .collect::<Vec<_>>();
        // The table has no order of its own.
        values.sort();
        values
    }

    /// A test-only product service: Forge never owns audit policy. Check the value through the
    /// registry, take a product step that can fail (`Failure::Prepare`), then write and audit in
    /// one transaction, update the snapshot and publish the reload.
    async fn save(
        &self,
        notifier: &dyn ConfigChangeNotifier,
        key: &str,
        value: &ConfigValue,
        failure: Failure,
    ) -> Result<SystemConfigEntry, WriteError> {
        let before = self.runtime.snapshot();
        let normalized = WRITE_REGISTRY.value_to_storage_for_key(&before, key, value)?;
        if failure == Failure::Prepare {
            return Err(WriteError::Prepare);
        }
        let backend = self.db.get_database_backend();
        let saved = with_transaction(self.db(), async |txn| -> Result<_, WriteError> {
            let saved = self
                .store
                .upsert_in(
                    txn,
                    SystemConfigUpsert {
                        updated_by: Some(42),
                        ..upsert(&normalized)
                    },
                )
                .await?;
            assert_eq!(
                self.runtime.snapshot(),
                before,
                "uncommitted writes must not reach the runtime"
            );
            // Redacted by the saved row, which knows a sensitivity the registry may not.
            let audit_value = config_value_audit_string(
                saved.value_type,
                normalized.as_str().to_owned(),
                saved.sensitivity(),
                |_| {},
            );
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                placeholders(
                    backend,
                    "INSERT INTO product_audit (config_key, action, value, actor) \
                     VALUES (?, ?, ?, ?)",
                ),
                [
                    key.into(),
                    (if failure == Failure::Audit {
                        "invalid"
                    } else {
                        "config.write"
                    })
                    .into(),
                    audit_value.into(),
                    (if failure == Failure::Commit {
                        Some(999_i64)
                    } else {
                        None
                    })
                    .into(),
                ],
            ))
            .await
            .map_err(|_| WriteError::Audit)?;
            Ok(saved)
        })
        .await?;
        self.runtime.apply(saved.clone());
        notifier
            .publish_reload(ConfigReloadMessage::new(
                aster_forge_utils::reverse_dns::ReverseDns::new("com.example.product"),
                writer(),
                [key],
            ))
            .await?;
        Ok(saved)
    }

    async fn assert_unchanged(
        &self,
        rows: &[SystemConfigEntry],
        snapshot: &aster_forge_config::system::SyncConfigSnapshot<WriteRegistry>,
        subscription: &mut PublishedReloads,
    ) {
        assert_eq!(self.store.list_all().await.expect("list"), rows);
        assert_eq!(&self.runtime.snapshot(), snapshot);
        assert_eq!(self.audit_values().await, Vec::<String>::new());
        assert!(subscription.try_next().is_none());
    }
}

/// The store writes the checked value's text as it is, on a sensitive system key; a value the
/// check refuses yields no `CheckedValue` to write. The registry supplies the row's metadata
/// (custom visibility is ignored), and the actor is recorded.
pub(super) async fn writes_are_verbatim(db: &DatabaseConnection, store: &SystemConfigStore) {
    let fixture = WriteFixture::new(db, store).await;
    let id = fixture
        .store
        .find("ttl")
        .await
        .expect("find")
        .expect("row")
        .id;
    for value in ["not-a-number", "61", "secret:v1:opaque-envelope", ""] {
        assert!(
            WRITE_REGISTRY
                .normalize_value(&WRITE_REGISTRY.lookup(|_: &str| None), "ttl", value)
                .is_err()
        );
    }
    for (value, stored) in [("1", "1"), (" 060 ", "60")] {
        let row = fixture
            .store
            .upsert(SystemConfigUpsert {
                visibility: Some(ConfigVisibility::Public),
                updated_by: Some(42),
                ..upsert(&write_value("ttl", value))
            })
            .await
            .expect("checked write");
        assert_eq!(row.id, id);
        assert_eq!(row.value, stored);
        assert_eq!(row.value_type, ConfigValueType::Number);
        assert!(row.is_sensitive);
        assert_eq!(row.source, ConfigSource::System);
        assert_eq!(row.visibility, ConfigVisibility::Private);
        assert_eq!(row.updated_by, Some(42));
        assert_eq!(fixture.store.find("ttl").await.expect("find"), Some(row));
    }
}

/// Values the registry rejects, and a value whose dependency fails, stop before the transaction.
pub(super) async fn validation_failures_change_nothing(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    let mut subscription = notifier.published();
    let rows = fixture.store.list_all().await.expect("list");
    let snapshot = fixture.runtime.snapshot();
    for value in [
        ConfigValue::from("invalid"),
        ConfigValue::from("NaN"),
        ConfigValue::from("0"),
        ConfigValue::from("61"),
        ConfigValue::StringArray(vec![]),
    ] {
        assert!(matches!(
            fixture.save(&notifier, "ttl", &value, Failure::None).await,
            Err(WriteError::Core(_))
        ));
        fixture
            .assert_unchanged(&rows, &snapshot, &mut subscription)
            .await;
    }
    let mut disabled = fixture
        .store
        .find("enabled")
        .await
        .expect("find")
        .expect("enabled");
    "false".clone_into(&mut disabled.value);
    fixture.runtime.apply(disabled);
    let snapshot = fixture.runtime.snapshot();
    assert!(matches!(
        fixture
            .save(&notifier, "ttl", &ConfigValue::from("5"), Failure::None)
            .await,
        Err(WriteError::Core(ConfigCoreError::RejectedValue { .. }))
    ));
    fixture
        .assert_unchanged(&rows, &snapshot, &mut subscription)
        .await;
}

/// A failed product step before the transaction, an audit failure, a failure at commit (where the backend defers a
/// constraint to commit; `MySQL` has no deferred constraints) and a rejected update leave the
/// table, the snapshot, the audit and the notifications unchanged, one after another on the same
/// state.
pub(super) async fn failures_stay_inside_the_transaction(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    let mut subscription = notifier.published();
    let rows = fixture.store.list_all().await.expect("list");
    let snapshot = fixture.runtime.snapshot();
    let mut failures = vec![Failure::Prepare, Failure::Audit];
    if db.get_database_backend() != DatabaseBackend::MySql {
        failures.push(Failure::Commit);
    }
    for failure in failures {
        let error = fixture
            .save(&notifier, "ttl", &ConfigValue::from("60"), failure)
            .await
            .expect_err("the save fails");
        match failure {
            Failure::Prepare => assert!(matches!(error, WriteError::Prepare), "{error:?}"),
            Failure::Audit => assert!(matches!(error, WriteError::Audit), "{error:?}"),
            Failure::Commit => assert!(matches!(error, WriteError::Database(_)), "{error:?}"),
            Failure::None => unreachable!(),
        }
        fixture
            .assert_unchanged(&rows, &snapshot, &mut subscription)
            .await;
    }

    reject_updates(fixture.db()).await;
    let error = fixture
        .save(&notifier, "ttl", &ConfigValue::from("60"), Failure::None)
        .await
        .expect_err("the update is rejected");
    assert!(
        matches!(
            error,
            WriteError::Store(SystemConfigStoreError::Database(_))
        ),
        "{error:?}"
    );
    fixture
        .assert_unchanged(&rows, &snapshot, &mut subscription)
        .await;
}

aster_forge_config::define_config_registry! {
    static TAKEOVER: ConfigRegistry<Takeover> = [TakeoverSettings];
}
aster_forge_config::define_config_group! {
    group TakeoverSettings: ConfigGroup<Takeover>;
    const LABEL: String = ("custom.label", || "default label".to_owned());
}

/// The audit redacts by the saved row's sensitivity: an overwrite of a sensitive custom row with
/// `sensitivity: None` (the row stays sensitive), and a write to a sensitive custom row that a
/// registry key declaring it not sensitive took over, are both redacted; a plain custom row is
/// audited as written.
pub(super) async fn audit_redaction_follows_the_saved_row(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert(&write_value("custom.token", "old token"))
        })
        .await
        .expect("a sensitive custom row");
    store
        .upsert(SystemConfigUpsert {
            sensitivity: Some(ConfigSensitivity::Sensitive),
            ..upsert(&write_value("custom.label", "old label"))
        })
        .await
        .expect("a sensitive custom row a registry will take over");
    let seeding = SystemConfigStore::connect(
        &SchemaPreflight::new(
            db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .require::<SystemConfigStore>()
        .run()
        .await
        .expect("preflight"),
        SystemConfigStoreConfig::new(&TAKEOVER, &[]),
    )
    .expect("store");
    seeding.ensure_defaults().await.expect("take over");
    let taken = store
        .find("custom.label")
        .await
        .expect("find")
        .expect("row");
    assert_eq!(
        (taken.source, taken.is_sensitive),
        (ConfigSource::System, true)
    );

    for (key, value) in [
        ("custom.token", "new token"),
        ("custom.label", "new label"),
        ("custom.plain", "plain value"),
    ] {
        let saved = fixture
            .save(&notifier, key, &ConfigValue::from(value), Failure::None)
            .await
            .expect("save");
        assert_eq!(saved.is_sensitive, key != "custom.plain", "{key}");
    }
    assert_eq!(
        fixture.audit_values().await,
        [ConfigValue::REDACTED, ConfigValue::REDACTED, "plain value"],
        "sorted"
    );
}

/// A notifier that checks, when the reload is published, that the commit and the snapshot
/// update already happened.
struct ObservingNotifier<'a> {
    fixture: &'a WriteFixture<'a>,
    inner: &'a InMemoryConfigNotifier,
}

#[async_trait::async_trait]
impl ConfigChangeNotifier for ObservingNotifier<'_> {
    async fn publish_reload(&self, message: ConfigReloadMessage) -> aster_forge_config::Result<()> {
        assert!(!message.keys.is_empty(), "a save names its key");
        assert_eq!(
            self.fixture.runtime.snapshot(),
            SyncConfigSnapshot::from_configs(self.fixture.store.list_all().await.expect("list")),
            "publish must follow the commit and the snapshot update"
        );
        assert_eq!(self.fixture.audit_values().await, [ConfigValue::REDACTED]);
        self.inner.publish_reload(message).await
    }

    async fn subscribe(&self) -> aster_forge_config::Result<ConfigNotification> {
        self.inner.subscribe().await
    }
}

struct FailingNotifier;

#[async_trait::async_trait]
impl ConfigChangeNotifier for FailingNotifier {
    async fn publish_reload(&self, _: ConfigReloadMessage) -> aster_forge_config::Result<()> {
        Err(ConfigNotificationError::ChannelClosed.into())
    }

    async fn subscribe(&self) -> aster_forge_config::Result<ConfigNotification> {
        Err(ConfigNotificationError::ChannelClosed.into())
    }
}

/// A successful save commits, updates the snapshot, then publishes the keys only, with the audit
/// redacted; a restart-only key commits and notifies without changing the running value; a
/// notification failure cannot undo a committed write.
pub(super) async fn committed_writes_update_the_snapshot_then_publish(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
) {
    let fixture = WriteFixture::new(db, store).await;
    let notifier = InMemoryConfigNotifier::default();
    let mut subscription = notifier.published();
    let observing = ObservingNotifier {
        fixture: &fixture,
        inner: &notifier,
    };
    let saved = fixture
        .save(
            &observing,
            "ttl",
            &ConfigValue::from(" 060 "),
            Failure::None,
        )
        .await
        .expect("save");
    assert_eq!(saved.value, "60");
    assert_eq!(
        fixture.store.find("ttl").await.expect("find").as_ref(),
        Some(&saved)
    );
    assert_eq!(
        fixture.runtime.snapshot(),
        SyncConfigSnapshot::from_configs(fixture.store.list_all().await.expect("list")),
        "the cache holds the saved row"
    );
    assert_eq!(fixture.audit_values().await, [ConfigValue::REDACTED]);
    assert_eq!(
        subscription.try_next().expect("published"),
        ConfigReloadMessage::new(
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.product"),
            writer(),
            ["ttl"]
        )
    );
    assert!(subscription.try_next().is_none());

    let saved = fixture
        .save(
            &notifier,
            "restart_ttl",
            &ConfigValue::from("60"),
            Failure::None,
        )
        .await
        .expect("restart-only save");
    assert_eq!(
        fixture.store.find("restart_ttl").await.expect("find"),
        Some(saved)
    );
    assert_eq!(
        RESTART_TTL_SETTING.read(&*fixture.runtime).expect("read"),
        Bounded::secs::<5>(),
        "held until restart"
    );
    assert_eq!(
        subscription.try_next().expect("published"),
        ConfigReloadMessage::new(
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.product"),
            writer(),
            ["restart_ttl"]
        ),
        "the reload names the restart-only key"
    );

    assert!(matches!(
        fixture
            .save(
                &FailingNotifier,
                "ttl",
                &ConfigValue::from("30"),
                Failure::None
            )
            .await,
        Err(WriteError::Core(ConfigCoreError::Notification(_)))
    ));
    assert_eq!(
        fixture
            .store
            .find("ttl")
            .await
            .expect("find")
            .expect("row")
            .value,
        "30"
    );
    assert_eq!(
        TTL_SETTING.read(&*fixture.runtime).expect("read"),
        Bounded::secs::<30>()
    );
}
