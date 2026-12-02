use aster_forge_db::external_auth::{AccountKey, ExternalAuthFlowStore, IdentityHash};
use aster_forge_db::transaction::with_transaction;
use sea_orm_migration::sea_orm::{ConnectionTrait, Database, DatabaseConnection};

use super::*;
use crate::ForgeMigrator;

async fn db() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    ForgeMigrator::up(&db, None).await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE external_auth_providers (id INTEGER PRIMARY KEY, key TEXT NOT NULL); \
         CREATE TABLE external_auth_identities (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, \
         provider_id INTEGER NOT NULL, identity_namespace TEXT NOT NULL, subject TEXT NOT NULL, \
         email_snapshot TEXT, display_name_snapshot TEXT, created_at TEXT NOT NULL, \
         updated_at TEXT NOT NULL, last_login_at TEXT); \
         INSERT INTO external_auth_providers (id, key) VALUES (1, 'github'), (2, 'oidc');",
    )
    .await
    .unwrap();
    db
}

async fn insert(db: &DatabaseConnection, rows: &[(i64, i64, i64, &str, &str)]) {
    for (id, user, provider, namespace, subject) in rows {
        db.execute_unprepared(&format!(
            "INSERT INTO external_auth_identities (id, user_id, provider_id, identity_namespace, \
             subject, email_snapshot, display_name_snapshot, created_at, updated_at, \
             last_login_at) VALUES ({id}, {user}, {provider}, '{namespace}', '{subject}', \
             'a@example.com', 'Alice', '2026-01-02 03:04:05.123456+00:00', \
             '2026-01-03 03:04:05+00:00', NULL)"
        ))
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn identities_are_rekeyed_with_their_provider_and_the_legacy_table_dropped() {
    let db = db().await;
    insert(
        &db,
        &[
            (1, 10, 1, "https://github.com", "Abc"),
            (2, 11, 1, "https://github.com", "abc"),
            (3, 12, 2, "https://issuer.example", "abç"),
        ],
    )
    .await;
    let manager = SchemaManager::new(&db);
    assert_eq!(
        LegacyIdentityImport::new().run(&manager).await.unwrap(),
        LegacyImportOutcome::Imported {
            inserted: 3,
            already_present: 0
        }
    );
    assert!(!manager.has_table("external_auth_identities").await.unwrap());
    assert!(manager.has_table("external_auth_providers").await.unwrap());
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    for (account, namespace, subject, provider) in [
        ("10", "https://github.com", "Abc", "github"),
        ("11", "https://github.com", "abc", "github"),
        ("12", "https://issuer.example", "abç", "oidc"),
    ] {
        let found = store
            .find_identity(&db, namespace, subject)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            found.account,
            AccountKey::new(account).unwrap(),
            "{subject}"
        );
        assert_eq!(found.identity, IdentityHash::of(namespace, subject));
        assert_eq!(found.provider_key, provider);
        assert_eq!(found.email_snapshot.as_deref(), Some("a@example.com"));
        assert_eq!(
            found.created_at.to_rfc3339(),
            "2026-01-02T03:04:05.123456+00:00"
        );
    }
    // A rerun finds no legacy table.
    assert_eq!(
        LegacyIdentityImport::new().run(&manager).await.unwrap(),
        LegacyImportOutcome::NoLegacyTable
    );
}

#[tokio::test]
async fn an_interrupted_import_resumes_and_only_drops() {
    let db = db().await;
    insert(&db, &[(1, 10, 1, "https://github.com", "1001")]).await;
    let manager = SchemaManager::new(&db);
    // The identity is already there, as after a copy whose drop did not happen.
    let _ = with_transaction(&db, async |txn| {
        ExternalAuthFlowStore::connect(txn)
            .await
            .unwrap()
            .insert_identity(
                txn,
                &aster_forge_db::external_auth::NewIdentity {
                    account: AccountKey::new("10").unwrap(),
                    provider_key: "github".into(),
                    identity_namespace: "https://github.com".into(),
                    subject: "1001".into(),
                    email_snapshot: None,
                    display_name_snapshot: None,
                    linked_at: chrono::Utc::now(),
                },
            )
            .await
    })
    .await
    .unwrap();
    assert_eq!(
        LegacyIdentityImport::new().run(&manager).await.unwrap(),
        LegacyImportOutcome::Imported {
            inserted: 0,
            already_present: 1
        }
    );
}

#[tokio::test]
async fn unmapped_providers_and_conflicts_fail_before_anything_changes() {
    let db = db().await;
    insert(&db, &[(1, 10, 9, "https://github.com", "1001")]).await;
    let manager = SchemaManager::new(&db);
    assert!(matches!(
        LegacyIdentityImport::new().run(&manager).await,
        Err(LegacyImportError::UnmappedProviders { rows: 1, .. })
    ));
    assert!(manager.has_table("external_auth_identities").await.unwrap());
    db.execute_unprepared("UPDATE external_auth_identities SET provider_id = 1")
        .await
        .unwrap();
    // Already linked to another account in the Forge table.
    let _ = with_transaction(&db, async |txn| {
        ExternalAuthFlowStore::connect(txn)
            .await
            .unwrap()
            .insert_identity(
                txn,
                &aster_forge_db::external_auth::NewIdentity {
                    account: AccountKey::new("99").unwrap(),
                    provider_key: "github".into(),
                    identity_namespace: "https://github.com".into(),
                    subject: "1001".into(),
                    email_snapshot: None,
                    display_name_snapshot: None,
                    linked_at: chrono::Utc::now(),
                },
            )
            .await
    })
    .await
    .unwrap();
    assert!(matches!(
        LegacyIdentityImport::new().run(&manager).await,
        Err(LegacyImportError::Conflicts { rows: 1, .. })
    ));
    assert!(manager.has_table("external_auth_identities").await.unwrap());
    db.execute_unprepared("ALTER TABLE external_auth_identities ADD COLUMN extra TEXT")
        .await
        .unwrap();
    assert!(matches!(
        LegacyIdentityImport::new().run(&manager).await,
        Err(LegacyImportError::ShapeMismatch { .. })
    ));
    assert!(matches!(
        LegacyIdentityImport::new()
            .from_table("aster_forge_external_auth_identities")
            .run(&manager)
            .await,
        Err(LegacyImportError::ForgeTable { .. })
    ));
}

/// The identity already in the Forge table is linked through another provider: a sign-in
/// through the legacy row's provider would be refused, so the import is a conflict and keeps the
/// legacy table.
#[tokio::test]
async fn an_identity_linked_through_another_provider_is_a_conflict() {
    let db = db().await;
    insert(&db, &[(1, 10, 1, "https://github.com", "1001")]).await;
    let _ = with_transaction(&db, async |txn| {
        ExternalAuthFlowStore::connect(txn)
            .await
            .unwrap()
            .insert_identity(
                txn,
                &aster_forge_db::external_auth::NewIdentity {
                    account: AccountKey::new("10").unwrap(),
                    provider_key: "oidc".into(),
                    identity_namespace: "https://github.com".into(),
                    subject: "1001".into(),
                    email_snapshot: None,
                    display_name_snapshot: None,
                    linked_at: chrono::Utc::now(),
                },
            )
            .await
    })
    .await
    .unwrap();
    let manager = SchemaManager::new(&db);
    assert!(matches!(
        LegacyIdentityImport::new().run(&manager).await,
        Err(LegacyImportError::Conflicts { rows: 1, .. })
    ));
    assert!(manager.has_table("external_auth_identities").await.unwrap());
}

/// Every key is read, the smallest one and those past a full batch included.
#[tokio::test]
async fn the_scan_reads_every_key_across_batches() {
    let db = db().await;
    let mut rows = vec![(i64::MIN, 10, 1, "https://github.com", "min".to_owned())];
    rows.extend((1..=500).map(|id| (id, 11, 1, "https://github.com", format!("s{id}"))));
    rows.push((i64::MAX, 12, 1, "https://github.com", "max".to_owned()));
    for (id, user, provider, namespace, subject) in &rows {
        insert(&db, &[(*id, *user, *provider, namespace, subject)]).await;
    }
    let manager = SchemaManager::new(&db);
    assert_eq!(
        LegacyIdentityImport::new().run(&manager).await.unwrap(),
        LegacyImportOutcome::Imported {
            inserted: 502,
            already_present: 0
        }
    );
    let store = ExternalAuthFlowStore::connect(&db).await.unwrap();
    for subject in ["min", "s500", "max"] {
        assert!(
            store
                .find_identity(&db, "https://github.com", subject)
                .await
                .unwrap()
                .is_some(),
            "{subject}"
        );
    }
}

/// Two legacy rows for one identity cannot both be imported: refused before anything changes,
/// also when the Forge table already holds the identity.
#[tokio::test]
async fn duplicate_legacy_identities_are_refused() {
    let db = db().await;
    insert(
        &db,
        &[
            (1, 10, 1, "https://github.com", "1001"),
            (2, 10, 1, "https://github.com", "1001"),
        ],
    )
    .await;
    let manager = SchemaManager::new(&db);
    assert!(matches!(
        LegacyIdentityImport::new().run(&manager).await,
        Err(LegacyImportError::DuplicateKeys { rows: 1, .. })
    ));
    let _ = with_transaction(&db, async |txn| {
        ExternalAuthFlowStore::connect(txn)
            .await
            .unwrap()
            .insert_identity(
                txn,
                &aster_forge_db::external_auth::NewIdentity {
                    account: AccountKey::new("10").unwrap(),
                    provider_key: "github".into(),
                    identity_namespace: "https://github.com".into(),
                    subject: "1001".into(),
                    email_snapshot: None,
                    display_name_snapshot: None,
                    linked_at: chrono::Utc::now(),
                },
            )
            .await
    })
    .await
    .unwrap();
    assert!(matches!(
        LegacyIdentityImport::new().run(&manager).await,
        Err(LegacyImportError::DuplicateKeys { rows: 1, .. })
    ));
    assert!(manager.has_table("external_auth_identities").await.unwrap());
}
