//! What a ready without a domain's tables costs: `FlowStores::connect` refuses it at startup.

use super::*;

/// `FlowStores::connect` checks the audit tables on its own `ready` (#606 review): a product
/// that did not extend the audit migrations is refused at startup, naming the audit domain,
/// even with an audit store connected elsewhere.
#[tokio::test]
async fn connect_refuses_a_ready_without_the_audit_tables() {
    let clock = Arc::new(ManualClock::new(at(T0)));
    let audited = memory_db().await;
    let audit = aster_forge_audit::AuditLogStore::connect(
        &ready_on(&audited, &clock).await,
        aster_forge_db::DbHandles::single(audited.clone()),
    )
    .expect("audit store");
    let unaudited = memory_db().await;
    let ready = run_product_migrations::<NoProduct>(
        &unaudited,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::verification::migrations())
            .extend(aster_forge_mail::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock.clone() as Arc<dyn TimeSource>),
    )
    .await
    .expect("migrate");

    let Err(refused) = FlowStores::connect(
        &ready,
        TokenKeys::derive(&master()),
        CooldownKey::derive(&master()),
        aster_forge_utils::id::RuntimeId::generate(),
        &audit,
        SecondFactors::None(
            aster_forge_auth::sign_in::NoSecondFactors::connect(&ready)
                .await
                .expect("no second factors"),
        ),
    ) else {
        panic!("a ready without the audit tables is refused");
    };
    assert_eq!(refused.domain(), &aster_forge_audit::DOMAIN);
}

/// With feature `external` the flows delete an account's external identities (a deletion, an
/// unproven reset, a temporary password that removes the other ways in), so a ready without the
/// external auth tables is refused at startup, naming that domain.
#[cfg(feature = "external")]
#[tokio::test]
async fn connect_refuses_a_ready_without_the_external_identities() {
    let clock = Arc::new(ManualClock::new(at(T0)));
    let db = memory_db().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::verification::migrations())
            .extend(aster_forge_mail::migrations())
            .extend(aster_forge_audit::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock.clone() as Arc<dyn TimeSource>),
    )
    .await
    .expect("migrate");
    let audit = aster_forge_audit::AuditLogStore::connect(
        &ready,
        aster_forge_db::DbHandles::single(db.clone()),
    )
    .expect("audit store");
    let Err(refused) = FlowStores::connect(
        &ready,
        TokenKeys::derive(&master()),
        CooldownKey::derive(&master()),
        aster_forge_utils::id::RuntimeId::generate(),
        &audit,
        SecondFactors::None(
            aster_forge_auth::sign_in::NoSecondFactors::connect(&ready)
                .await
                .expect("no second factors"),
        ),
    ) else {
        panic!("a ready without the external auth tables is refused");
    };
    assert_eq!(refused.domain(), &aster_forge_auth::external::store::DOMAIN);
}
