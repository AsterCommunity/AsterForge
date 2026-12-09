//! The migration set agrees with the entities (names, identifiers, schema equals entity on every
//! backend), the release schema snapshots, and the adoption of the products' legacy tables.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeStore as _, TableSpec};
use aster_forge_db_migration::legacy::{LegacyImportError, LegacyImportOutcome};
use aster_forge_db_migration::test_support::{
    EntityTable, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{
    ForgeForeignKey, ForgeMigrations, ForgeTableName, run_product_migrations,
};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{DatabaseBackend, DatabaseConnection, Statement};

use super::names::{identities, login_flows, pending_flows};
use super::{
    legacy, m20261203_000001_external_auth_identities as identities_entry,
    m20261203_000002_external_auth_login_flows as login_entry,
    m20261203_000003_external_auth_pending_flows as pending_entry, migrations,
};
use crate::store::ExternalIdentityStore;
use crate::store::{identity, login_flow, pending_flow};
use crate::testing::{ACCOUNTS, Backend, NoProduct, lock, seed_accounts};

/// The entities carry their names as literals; the frozen entries use [`super::names`].
#[test]
fn the_entities_use_the_migration_names() {
    for (spec, table, columns) in [
        (
            TableSpec::of::<identity::Entity>(),
            identities::TABLE,
            identities::COLUMNS,
        ),
        (
            TableSpec::of::<login_flow::Entity>(),
            login_flows::TABLE,
            login_flows::COLUMNS,
        ),
        (
            TableSpec::of::<pending_flow::Entity>(),
            pending_flows::TABLE,
            pending_flows::COLUMNS,
        ),
    ] {
        assert_eq!(spec.table(), table);
        assert_eq!(spec.columns(), columns, "{table} columns, in table order");
    }
}

/// The set is the external auth domain's, declares all three tables, and its entry names are a
/// persistent contract.
#[test]
fn the_set_is_the_external_auth_domain_with_its_entries() {
    let set = migrations();
    assert_eq!(set.domain(), &crate::store::DOMAIN);
    assert_eq!(
        set.domain().to_string(),
        "com.astercosm.forge.external_auth"
    );
    assert_eq!(
        <ExternalIdentityStore as aster_forge_db::schema::ForgeStore>::DOMAIN,
        crate::store::DOMAIN
    );
    for (entry, name, table) in [
        (
            &identities_entry::ENTRY,
            "m20261203_000001_external_auth_identities",
            identities::TABLE,
        ),
        (
            &login_entry::ENTRY,
            "m20261203_000002_external_auth_login_flows",
            login_flows::TABLE,
        ),
        (
            &pending_entry::ENTRY,
            "m20261203_000003_external_auth_pending_flows",
            pending_flows::TABLE,
        ),
    ] {
        assert_eq!(entry.name(), name);
        assert_eq!(entry.table(), table);
        assert_forge_identifiers(entry);
    }
    let mut declared: Vec<_> = ExternalIdentityStore::tables()
        .into_iter()
        .chain(crate::store::ExternalAuthFlowStore::tables())
        .map(|spec| spec.table().to_owned())
        .collect();
    declared.sort();
    assert_eq!(
        declared,
        [identities::TABLE, login_flows::TABLE, pending_flows::TABLE]
    );
}

/// The tables as the entities describe them, plus the indexes and byte-wise keys the entries
/// create.
fn entity_tables() -> [EntityTable; 3] {
    use identities as i;
    [
        EntityTable::of::<identity::Entity>()
            .unique_index(
                i::NAMESPACE_SUBJECT_INDEX,
                &[i::IDENTITY_NAMESPACE, i::SUBJECT],
            )
            .unique_index(i::PROVIDER_SUBJECT_INDEX, &[i::PROVIDER_ID, i::SUBJECT])
            .unique_index(i::ACCOUNT_PROVIDER_INDEX, &[i::ACCOUNT_ID, i::PROVIDER_ID])
            .index(
                i::ACCOUNT_CREATED_ID_INDEX,
                &[i::ACCOUNT_ID, i::CREATED_AT, i::ID],
            )
            .binary_key(i::IDENTITY_NAMESPACE)
            .binary_key(i::SUBJECT)
            .foreign_key(ForgeForeignKey::new(
                i::ACCOUNT_KEY,
                i::ACCOUNT_ID,
                ForgeTableName::new(aster_forge_auth::ACCOUNTS_TABLE),
                "id",
            )),
        EntityTable::of::<login_flow::Entity>()
            .index(login_flows::EXPIRES_AT_INDEX, &[login_flows::EXPIRES_AT])
            .binary_key(login_flows::STATE_HASH)
            .binary_key(login_flows::BROWSER_BINDING_HASH),
        EntityTable::of::<pending_flow::Entity>()
            .index(
                pending_flows::EXPIRES_AT_INDEX,
                &[pending_flows::EXPIRES_AT],
            )
            .binary_key(pending_flows::FLOW_HASH)
            .binary_key(pending_flows::BROWSER_BINDING_HASH),
    ]
}

/// The sets the external auth domain's set requires: the account table its identities reference.
fn required() -> ForgeMigrations {
    ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations())
}

async fn migrate(db: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        db,
        required().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("external auth migrations");
}

async fn schema_equals_entity(backend: Backend) {
    let (migrated, migrated_db) = backend.open().await;
    let (expected, expected_db) = backend.open().await;
    migrate(&migrated_db).await;
    assert_schema_equals_entities(&migrated_db, &expected_db, required(), entity_tables()).await;
    migrated_db.close().await.expect("close");
    migrated.cleanup().await;
    expected_db.close().await.expect("close");
    expected.cleanup().await;
}

/// The release schema snapshots (`schema/<backend>/<table>.sql`): they match what the set
/// creates, and released entries never change. Regenerate with
/// `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
async fn schema_snapshot(backend: Backend) {
    let (current, current_db) = backend.open().await;
    let (released, released_db) = backend.open().await;
    aster_forge_db_migration::test_support::assert_schema_snapshot(
        &current_db,
        &released_db,
        required(),
        [migrations()],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current_db.close().await.expect("close");
    current.cleanup().await;
    released_db.close().await.expect("close");
    released.cleanup().await;
}

// --- Adoption of the legacy tables ---------------------------------------------------------------

/// The products' shipped migration: `external_auth_identities` exactly as `AsterDrive`
/// (`m20260517_000001_add_external_auth`) and `AsterYggdrasil` (`foundation_schema`) create it,
/// foreign keys and unique indexes included, and their two flow tables.
struct LegacyExternalAuth;

impl MigrationName for LegacyExternalAuth {
    fn name(&self) -> &'static str {
        "m20260517_000001_add_external_auth"
    }
}

fn legacy_timestamp(backend: DatabaseBackend, column: &'static str) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    if backend == DatabaseBackend::MySql {
        definition.custom(Alias::new("datetime(6)"));
    } else {
        definition.timestamp_with_time_zone();
    }
    definition
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for LegacyExternalAuth {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for parent in ["users", "external_auth_providers"] {
            manager
                .create_table(
                    Table::create()
                        .table(Alias::new(parent))
                        .col(legacy_id())
                        .to_owned(),
                )
                .await?;
        }
        manager
            .create_table(legacy_identities(manager.get_database_backend()))
            .await?;
        for (name, columns) in [
            (
                "idx_external_auth_identities_provider_subject",
                ["provider_id", "subject"],
            ),
            (
                "idx_external_auth_identities_namespace_subject",
                ["identity_namespace", "subject"],
            ),
            (
                "idx_external_auth_identities_user_provider",
                ["user_id", "provider_id"],
            ),
        ] {
            let mut index = Index::create();
            index
                .name(name)
                .table(Alias::new(legacy::IDENTITIES_TABLE))
                .unique();
            for column in columns {
                index.col(Alias::new(column));
            }
            manager.create_index(index).await?;
        }
        for (table, key) in [
            (legacy::LOGIN_FLOWS_TABLE, "state_hash"),
            (legacy::PENDING_FLOWS_TABLE, "flow_token_hash"),
        ] {
            manager
                .create_table(
                    Table::create()
                        .table(Alias::new(table))
                        .col(legacy_id())
                        .col(ColumnDef::new(Alias::new(key)).string_len(64).not_null())
                        .col(
                            legacy_timestamp(manager.get_database_backend(), "expires_at")
                                .not_null(),
                        )
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

fn legacy_id() -> ColumnDef {
    ColumnDef::new(Alias::new("id"))
        .big_integer()
        .not_null()
        .auto_increment()
        .primary_key()
        .to_owned()
}

fn legacy_identities(backend: DatabaseBackend) -> TableCreateStatement {
    let table = Alias::new(legacy::IDENTITIES_TABLE);
    let reference = |column: &str, parent: &str| {
        ForeignKey::create()
            .from(table.clone(), Alias::new(column))
            .to(Alias::new(parent), Alias::new("id"))
            .on_delete(ForeignKeyAction::Cascade)
            .to_owned()
    };
    Table::create()
        .table(table.clone())
        .col(legacy_id())
        .col(
            ColumnDef::new(Alias::new("user_id"))
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("provider_id"))
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("identity_namespace"))
                .string_len(512)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("subject"))
                .string_len(255)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("email_snapshot"))
                .string_len(255)
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new("display_name_snapshot"))
                .string_len(255)
                .null(),
        )
        .col(legacy_timestamp(backend, "created_at").not_null())
        .col(legacy_timestamp(backend, "updated_at").not_null())
        .col(legacy_timestamp(backend, "last_login_at").null())
        .foreign_key(&mut reference("user_id", "users"))
        .foreign_key(&mut reference("provider_id", "external_auth_providers"))
        .to_owned()
}

/// The account import that comes before the identities' (the identities reference accounts).
struct ImportAccounts;

impl MigrationName for ImportAccounts {
    fn name(&self) -> &'static str {
        "m20261204_000000_import_accounts"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ImportAccounts {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        seed_accounts(manager.get_connection(), ACCOUNTS).await
    }
}

/// The adoption migration: the identities imported, the flows discarded.
struct AdoptExternalAuth;

impl MigrationName for AdoptExternalAuth {
    fn name(&self) -> &'static str {
        "m20261204_000001_adopt_forge_external_auth"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for AdoptExternalAuth {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::identities().run(manager).await?;
        legacy::login_flows().discard(manager).await?;
        legacy::pending_flows().discard(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyExternalAuth)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(LegacyExternalAuth),
            Box::new(ImportAccounts),
            Box::new(AdoptExternalAuth),
        ]
    }
}

async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql).await.expect(sql);
}

fn time(text: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(text)
        .expect("time")
        .to_utc()
}

/// Inserts one row of `values` into `table`'s `columns`.
async fn insert(db: &DatabaseConnection, table: &str, columns: &[&str], values: Vec<Value>) {
    let statement = Query::insert()
        .into_table(Alias::new(table))
        .columns(columns.iter().map(|column| Alias::new(*column)))
        .values_panic(values.into_iter().map(Expr::val))
        .to_owned();
    db.execute(&statement).await.expect("insert");
}

const IDENTITY_COLUMNS: [&str; 10] = [
    "id",
    "user_id",
    "provider_id",
    "identity_namespace",
    "subject",
    "email_snapshot",
    "display_name_snapshot",
    "created_at",
    "updated_at",
    "last_login_at",
];

/// A Forge identity row with `id`, `account` and `provider`.
async fn insert_forge(
    db: &DatabaseConnection,
    id: i64,
    account: i64,
    provider: i64,
    subject: &str,
) {
    let mut columns = IDENTITY_COLUMNS.to_vec();
    columns[1] = identities::ACCOUNT_ID;
    insert(
        db,
        identities::TABLE,
        &columns,
        vec![
            id.into(),
            account.into(),
            provider.into(),
            ISSUER.into(),
            subject.into(),
            Option::<String>::None.into(),
            Option::<String>::None.into(),
            time("2026-05-01T10:00:00Z").into(),
            time("2026-05-01T10:00:00Z").into(),
            Option::<chrono::DateTime<chrono::Utc>>::None.into(),
        ],
    )
    .await;
}

const ISSUER: &str = "https://accounts.example.com";
const OTHER_ISSUER: &str = "https://other.example.com";

/// Legacy rows: users 1–3, providers 1–2, identities with ids 3, 40 and 41 (ids kept), one never
/// signed in. (`MySQL`'s default collation made the legacy keys case-insensitive, so no product
/// holds two identities differing only in case.)
async fn seed_legacy(db: &DatabaseConnection) {
    for id in [1_i64, 2, 3] {
        insert(db, "users", &["id"], vec![id.into()]).await;
    }
    for id in [1_i64, 2] {
        insert(db, "external_auth_providers", &["id"], vec![id.into()]).await;
    }
    let rows = [
        LegacyRow {
            id: 3,
            user: 1,
            provider: 1,
            namespace: ISSUER,
            subject: "AbC",
            email: Some("a@example.com"),
            name: Some("Alice"),
            created: "2026-05-01T10:00:00Z",
            last_login: Some("2026-05-02T10:00:00Z"),
        },
        LegacyRow {
            id: 40,
            user: 3,
            provider: 2,
            namespace: OTHER_ISSUER,
            subject: "abc",
            email: None,
            name: None,
            created: "2026-05-03T10:00:00Z",
            last_login: None,
        },
        LegacyRow {
            id: 41,
            user: 2,
            provider: 2,
            namespace: "qq:101",
            subject: "openid-1",
            email: Some("b@example.com"),
            name: Some("Bob"),
            created: "2026-05-04T10:00:00Z",
            last_login: Some("2026-05-05T10:00:00Z"),
        },
    ];
    for row in rows {
        insert(
            db,
            legacy::IDENTITIES_TABLE,
            &IDENTITY_COLUMNS,
            vec![
                row.id.into(),
                row.user.into(),
                row.provider.into(),
                row.namespace.into(),
                row.subject.into(),
                row.email.map(str::to_owned).into(),
                row.name.map(str::to_owned).into(),
                time(row.created).into(),
                time(row.last_login.unwrap_or(row.created)).into(),
                row.last_login.map(time).into(),
            ],
        )
        .await;
    }
}

/// One legacy identity row.
struct LegacyRow {
    id: i64,
    user: i64,
    provider: i64,
    namespace: &'static str,
    subject: &'static str,
    email: Option<&'static str>,
    name: Option<&'static str>,
    created: &'static str,
    last_login: Option<&'static str>,
}

async fn has_table(db: &DatabaseConnection, table: &str) -> bool {
    SchemaManager::new(db)
        .has_table(table)
        .await
        .expect("catalog")
}

/// `(id, account_id, provider_id, namespace, subject)` of every Forge identity, by id.
async fn imported(db: &DatabaseConnection) -> Vec<(i64, i64, i64, String, String)> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT id, account_id, provider_id, identity_namespace, subject FROM {} ORDER BY id",
            identities::TABLE
        ),
    ))
    .await
    .expect("rows")
    .iter()
    .map(|row| {
        (
            row.try_get_by_index(0).expect("id"),
            row.try_get_by_index(1).expect("account"),
            row.try_get_by_index(2).expect("provider"),
            row.try_get_by_index(3).expect("namespace"),
            row.try_get_by_index(4).expect("subject"),
        )
    })
    .collect()
}

/// The adoption moves every identity with its id, `user_id` becoming `account_id`; the
/// snapshots and times come along; the flows are dropped; on `PostgreSQL` the sequence moved, so
/// the next row gets a new id; a rerun finds no legacy table.
async fn adoption_moves_identities(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    seed_legacy(&db).await;
    let ready = run_product_migrations::<Adopted>(
        &db,
        required().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("adopt");
    for table in [
        legacy::IDENTITIES_TABLE,
        legacy::LOGIN_FLOWS_TABLE,
        legacy::PENDING_FLOWS_TABLE,
    ] {
        assert!(!has_table(&db, table).await, "{table} dropped");
    }
    let issuer = ISSUER.to_owned();
    assert_eq!(
        imported(&db).await,
        vec![
            (3, 1, 1, issuer.clone(), "AbC".to_owned()),
            (40, 3, 2, OTHER_ISSUER.to_owned(), "abc".to_owned()),
            (41, 2, 2, "qq:101".to_owned(), "openid-1".to_owned()),
        ]
    );
    let store = ExternalIdentityStore::connect(&ready).expect("store");
    let alice = store
        .find(
            &crate::store::IdentityNamespace::new(issuer).expect("namespace"),
            &crate::store::IdentitySubject::new("AbC").expect("subject"),
        )
        .await
        .expect("find")
        .expect("imported");
    assert_eq!(alice.account, aster_forge_auth::AccountId::new(1));
    assert_eq!(alice.email_snapshot.as_deref(), Some("a@example.com"));
    assert_eq!(alice.display_name_snapshot.as_deref(), Some("Alice"));
    assert_eq!(alice.created_at, time("2026-05-01T10:00:00Z"));
    assert_eq!(alice.last_login_at, Some(time("2026-05-02T10:00:00Z")));
    let fresh = [
        identities::ACCOUNT_ID,
        identities::PROVIDER_ID,
        identities::IDENTITY_NAMESPACE,
        identities::SUBJECT,
        identities::CREATED_AT,
        identities::UPDATED_AT,
    ];
    insert(
        &db,
        identities::TABLE,
        &fresh,
        vec![
            3_i64.into(),
            1_i64.into(),
            "n".into(),
            "s".into(),
            time("2026-06-01T00:00:00Z").into(),
            time("2026-06-01T00:00:00Z").into(),
        ],
    )
    .await;
    assert!(
        imported(&db).await.last().expect("new row").0 > 41,
        "the id sequence moved past the imported ids"
    );
    assert_eq!(
        legacy::identities()
            .run(&SchemaManager::new(&db))
            .await
            .expect("rerun"),
        LegacyImportOutcome::NoLegacyTable
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An identity already in the Forge table under another id refuses the import before anything
/// changes; an interrupted import (rows copied, legacy table not dropped) resumes by dropping;
/// an already copied row with another account is a conflict; the flow imports only discard.
async fn adoption_refuses_conflicts_and_resumes(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    seed_legacy(&db).await;
    run_product_migrations::<PreAdoption>(
        &db,
        required().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge tables");
    seed_accounts(&db, ACCOUNTS).await.expect("accounts");
    let manager = SchemaManager::new(&db);
    // The identity of legacy row 3, linked again under id 900.
    insert_forge(&db, 900, 1, 2, "AbC").await;
    let error = legacy::identities()
        .run(&manager)
        .await
        .expect_err("duplicate identity");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. }
                if key == &vec!["identity_namespace".to_owned(), "subject".to_owned()]
        ),
        "{error}"
    );
    assert!(
        has_table(&db, legacy::IDENTITIES_TABLE).await,
        "nothing changed"
    );
    assert_eq!(imported(&db).await.len(), 1);
    execute(
        &db,
        &format!("DELETE FROM {} WHERE id = 900", identities::TABLE),
    )
    .await;

    // Interrupted after copying row 41 (the legacy table still exists), with another account.
    execute(
        &db,
        &format!(
            "INSERT INTO {} (id, account_id, provider_id, identity_namespace, subject, \
             email_snapshot, display_name_snapshot, created_at, updated_at, last_login_at) \
             SELECT id, user_id + 5, provider_id, identity_namespace, subject, email_snapshot, \
             display_name_snapshot, created_at, updated_at, last_login_at \
             FROM external_auth_identities WHERE id = 41",
            identities::TABLE
        ),
    )
    .await;
    let error = legacy::identities()
        .run(&manager)
        .await
        .expect_err("diverged account");
    assert!(
        matches!(&error, LegacyImportError::Conflicts { key, rows: 1, .. } if key == &vec!["id".to_owned()]),
        "{error}"
    );
    execute(
        &db,
        &format!(
            "UPDATE {} SET account_id = 2 WHERE id = 41",
            identities::TABLE
        ),
    )
    .await;
    assert_eq!(
        legacy::identities().run(&manager).await.expect("resume"),
        LegacyImportOutcome::Imported {
            inserted: 2,
            already_present: 1
        }
    );
    assert!(matches!(
        legacy::login_flows().run(&manager).await,
        Err(LegacyImportError::ShapeMismatch { .. })
    ));
    assert!(has_table(&db, legacy::LOGIN_FLOWS_TABLE).await);
    for flows in [legacy::login_flows(), legacy::pending_flows()] {
        assert_eq!(
            flows.discard(&manager).await.expect("discard"),
            LegacyImportOutcome::Discarded
        );
        assert_eq!(
            flows.discard(&manager).await.expect("again"),
            LegacyImportOutcome::NoLegacyTable
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Legacy rows that share a unique key are refused before anything changes, also on a key with
/// a derived column: (`account_id`, `provider_id`) is checked on its legacy source `user_id`.
/// (A product's own unique index rules this out; the check guards a table that lost it.)
async fn adoption_refuses_duplicates_on_a_derived_key(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    seed_legacy(&db).await;
    // `MySQL` keeps an index for the `user_id` foreign key; give it a plain one first.
    SchemaManager::new(&db)
        .create_index(
            Index::create()
                .name("idx_test_external_auth_identities_user")
                .table(Alias::new(legacy::IDENTITIES_TABLE))
                .col(Alias::new("user_id"))
                .to_owned(),
        )
        .await
        .expect("plain user index");
    SchemaManager::new(&db)
        .drop_index(
            Index::drop()
                .name("idx_external_auth_identities_user_provider")
                .table(Alias::new(legacy::IDENTITIES_TABLE))
                .to_owned(),
        )
        .await
        .expect("drop the legacy unique index");
    // Legacy row 3 holds (user 1, provider 1); this one repeats it under another identity.
    insert(
        &db,
        legacy::IDENTITIES_TABLE,
        &IDENTITY_COLUMNS,
        vec![
            50_i64.into(),
            1_i64.into(),
            1_i64.into(),
            "https://third.example.com".into(),
            "dup".into(),
            Option::<String>::None.into(),
            Option::<String>::None.into(),
            time("2026-05-06T10:00:00Z").into(),
            time("2026-05-06T10:00:00Z").into(),
            Option::<chrono::DateTime<chrono::Utc>>::None.into(),
        ],
    )
    .await;
    run_product_migrations::<PreAdoption>(
        &db,
        required().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge tables");
    seed_accounts(&db, ACCOUNTS).await.expect("accounts");
    let error = legacy::identities()
        .run(&SchemaManager::new(&db))
        .await
        .expect_err("duplicate account and provider");
    assert!(
        matches!(
            &error,
            LegacyImportError::DuplicateKeys { key, values, .. }
                if key == &vec!["account_id".to_owned(), "provider_id".to_owned()]
                    && values == &vec![vec!["1".to_owned(), "1".to_owned()]]
        ),
        "{error}"
    );
    assert!(imported(&db).await.is_empty(), "nothing copied");
    assert!(has_table(&db, legacy::IDENTITIES_TABLE).await);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The identity table references the account table, `ON DELETE RESTRICT`: an identity of an
/// account that does not exist is refused, and an account with an identity is never deleted from
/// under it.
async fn identities_reference_accounts(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate(&db).await;
    seed_accounts(&db, ACCOUNTS).await.expect("accounts");
    insert_forge(&db, 1, 1, 1, "kept").await;
    let mut columns = IDENTITY_COLUMNS.to_vec();
    columns[1] = identities::ACCOUNT_ID;
    let orphan = Query::insert()
        .into_table(Alias::new(identities::TABLE))
        .columns(columns.iter().map(|column| Alias::new(*column)))
        .values_panic(
            [
                Value::from(2_i64),
                999_i64.into(),
                1_i64.into(),
                ISSUER.into(),
                "orphan".into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                time("2026-05-01T10:00:00Z").into(),
                time("2026-05-01T10:00:00Z").into(),
                Option::<chrono::DateTime<chrono::Utc>>::None.into(),
            ]
            .into_iter()
            .map(Expr::val),
        )
        .to_owned();
    assert!(
        db.execute(&orphan).await.is_err(),
        "no identity without its account"
    );
    let delete = format!(
        "DELETE FROM {} WHERE id = 1",
        aster_forge_auth::ACCOUNTS_TABLE
    );
    assert!(
        db.execute_sql(&delete).await.is_err(),
        "an account with an identity is never deleted"
    );
    assert_eq!(imported(&db).await.len(), 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Identities imported before their accounts are refused before anything changes, naming every
/// missing account; with the accounts in place the same import runs.
async fn adoption_before_the_accounts_names_them(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    seed_legacy(&db).await;
    run_product_migrations::<PreAdoption>(
        &db,
        required().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge tables");
    seed_accounts(&db, [2]).await.expect("one account");
    let manager = SchemaManager::new(&db);
    let error = legacy::identities()
        .run(&manager)
        .await
        .expect_err("accounts missing");
    assert!(
        matches!(
            &error,
            LegacyImportError::MissingParents { column: "account_id", ids, .. } if ids == &[1, 3]
        ),
        "{error}"
    );
    assert!(
        has_table(&db, legacy::IDENTITIES_TABLE).await,
        "nothing changed"
    );
    assert_eq!(imported(&db).await, Vec::new());
    seed_accounts(&db, ACCOUNTS).await.expect("accounts");
    legacy::identities().run(&manager).await.expect("import");
    assert_eq!(imported(&db).await.len(), 3);
    db.close().await.expect("close");
    database.cleanup().await;
}

async fn contract(backend: Backend) {
    identities_reference_accounts(backend).await;
    schema_equals_entity(backend).await;
    schema_snapshot(backend).await;
    adoption_moves_identities(backend).await;
    adoption_refuses_conflicts_and_resumes(backend).await;
    adoption_refuses_duplicates_on_a_derived_key(backend).await;
    adoption_before_the_accounts_names_them(backend).await;
}

#[tokio::test]
async fn sqlite_migrations() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_migrations() {
    contract(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_migrations() {
    contract(Backend::MySql).await;
}
