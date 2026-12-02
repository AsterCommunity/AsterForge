use sea_orm_migration::sea_orm::{ConnectionTrait, Database};

use super::*;

#[tokio::test]
async fn short_lived_tables_are_discarded_idempotently() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE contact_verification_tokens (id INTEGER PRIMARY KEY); \
         CREATE TABLE external_auth_login_flows (id INTEGER PRIMARY KEY); \
         CREATE TABLE external_auth_email_verification_flows (id INTEGER PRIMARY KEY); \
         CREATE TABLE aster_forge_verification_tokens (id INTEGER PRIMARY KEY);",
    )
    .await
    .unwrap();
    let manager = SchemaManager::new(&db);
    let discards = [
        #[cfg(feature = "verification")]
        LegacyDiscard::contact_verification_tokens(),
        #[cfg(feature = "external-auth-flows")]
        LegacyDiscard::external_auth_login_flows(),
        #[cfg(feature = "external-auth-flows")]
        LegacyDiscard::external_auth_pending_flows(),
    ];
    for discard in &discards {
        assert_eq!(
            discard.discard(&manager).await.unwrap(),
            LegacyImportOutcome::Discarded
        );
        assert_eq!(
            discard.discard(&manager).await.unwrap(),
            LegacyImportOutcome::NoLegacyTable
        );
        // Any Forge-owned table is refused, not only the discard's own replacement.
        for forge_table in [
            "aster_forge_verification_tokens",
            "aster_forge_external_auth_pending_flows",
            "ASTER_FORGE_migrations",
        ] {
            assert!(matches!(
                discard
                    .clone()
                    .from_table(forge_table)
                    .discard(&manager)
                    .await,
                Err(LegacyImportError::ForgeTable { .. })
            ));
        }
    }
    assert!(
        manager
            .has_table("aster_forge_verification_tokens")
            .await
            .unwrap()
    );
}
