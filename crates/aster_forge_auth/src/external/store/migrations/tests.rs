//! The migration set agrees with the entities (names, identifiers, schema equals entity on every
//! backend), the release schema snapshots, and the adoption of the products' legacy tables.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeStore as _, TableSpec};
use aster_forge_db_migration::legacy::{LegacyImportError, LegacyImportOutcome};
use aster_forge_db_migration::testing::{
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
use crate::external::store::ExternalIdentityStore;
use crate::external::store::{identity, login_flow, pending_flow};
use crate::external::testing::{ACCOUNTS, Backend, NoProduct, lock, seed_accounts};

/// Every identity column, in table order.
const IDENTITY_COLUMNS: &[&str] = &[
    identities::ID,
    identities::ACCOUNT_ID,
    identities::PROVIDER_ID,
    identities::IDENTITY_NAMESPACE,
    identities::SUBJECT,
    identities::EMAIL_SNAPSHOT,
    identities::DISPLAY_NAME_SNAPSHOT,
    identities::CREATED_AT,
    identities::UPDATED_AT,
    identities::LAST_LOGIN_AT,
];

/// Every login flow column, in table order.
const LOGIN_FLOW_COLUMNS: &[&str] = &[
    login_flows::STATE_HASH,
    login_flows::BROWSER_BINDING_HASH,
    login_flows::PROVIDER_ID,
    login_flows::NONCE,
    login_flows::PKCE_VERIFIER,
    login_flows::REDIRECT_URI,
    login_flows::RETURN_PATH,
    login_flows::CREATED_AT,
    login_flows::EXPIRES_AT,
    login_flows::CONSUMED_AT,
];

/// Every pending flow column, in table order.
const PENDING_FLOW_COLUMNS: &[&str] = &[
    pending_flows::FLOW_HASH,
    pending_flows::BROWSER_BINDING_HASH,
    pending_flows::PROVIDER_ID,
    pending_flows::IDENTITY_NAMESPACE,
    pending_flows::SUBJECT,
    pending_flows::PROVIDER_EMAIL,
    pending_flows::DISPLAY_NAME,
    pending_flows::PREFERRED_USERNAME,
    pending_flows::RETURN_PATH,
    pending_flows::CREATED_AT,
    pending_flows::EXPIRES_AT,
    pending_flows::CONSUMED_AT,
];

/// The entities carry their names as literals; the frozen entries use [`super::names`].
#[test]
fn the_entities_use_the_migration_names() {
    for (spec, table, columns) in [
        (
            TableSpec::of::<identity::Entity>(),
            identities::TABLE,
            IDENTITY_COLUMNS,
        ),
        (
            TableSpec::of::<login_flow::Entity>(),
            login_flows::TABLE,
            LOGIN_FLOW_COLUMNS,
        ),
        (
            TableSpec::of::<pending_flow::Entity>(),
            pending_flows::TABLE,
            PENDING_FLOW_COLUMNS,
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
    assert_eq!(set.domain(), &crate::external::store::DOMAIN);
    assert_eq!(
        set.domain().to_string(),
        "com.astercosm.forge.external_auth"
    );
    assert_eq!(
        <ExternalIdentityStore as aster_forge_db::schema::ForgeStore>::DOMAIN,
        crate::external::store::DOMAIN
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
        .chain(crate::external::store::ExternalAuthFlowStore::tables())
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
                ForgeTableName::new(crate::ACCOUNTS_TABLE),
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
    ForgeMigrations::new().extend(crate::accounts::migrations())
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

/// The release schema snapshots of every table of the crate (`schema/<backend>/<table>.sql`,
/// #169): they match what the crate's migration sets create, and released entries never change.
/// The check takes all of the crate's sets at once (a snapshot without its table is a removed
/// table), so it runs where every set is compiled. Regenerate with
/// `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1`.
#[cfg(feature = "mfa")]
async fn schema_snapshot(backend: Backend) {
    let (current, current_db) = backend.open().await;
    let (released, released_db) = backend.open().await;
    aster_forge_db_migration::testing::assert_schema_snapshot(
        &current_db,
        &released_db,
        ForgeMigrations::new(),
        [
            crate::accounts::migrations(),
            crate::mfa::migrations(),
            crate::verification::migrations(),
            migrations(),
        ],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema")),
    )
    .await;
    current_db.close().await.expect("close");
    current.cleanup().await;
    released_db.close().await.expect("close");
    released.cleanup().await;
}

// --- Adoption of the legacy tables ---------------------------------------------------------------

mod adoption;
use adoption::{
    adoption_before_the_accounts_names_them, adoption_moves_identities,
    adoption_refuses_conflicts_and_resumes, adoption_refuses_duplicates_on_a_derived_key,
    identities_reference_accounts,
};

async fn contract(backend: Backend) {
    identities_reference_accounts(backend).await;
    schema_equals_entity(backend).await;
    #[cfg(feature = "mfa")]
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
