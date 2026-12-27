//! The product's legacy recovery codes through the administrative flows (feature
//! `legacy-recovery-codes`): removing the other ways in and resetting the second factors delete
//! them in the same transaction; keeping the other ways in leaves them.

use aster_forge_auth::AccountId;
use aster_forge_auth::accounts::lifecycle::OtherWaysIn;
use aster_forge_auth::flows::AdminOutcome;

use super::admin::temporary_password;
use super::admin_batch::run;
use super::legacy_support::{LegacyCodes, legacy_unused, seed_legacy};
use super::*;

/// Installs the product's legacy hook on the world's MFA store before the flows are built.
fn install_legacy(world: &mut World, legacy: LegacyCodes) {
    let SecondFactors::Mfa(store) = &world.second_factors else {
        panic!("the legacy codes need the MFA store");
    };
    world.second_factors = SecondFactors::Mfa(store.clone().with_legacy_recovery_codes(legacy));
}

/// Removing the other ways in deletes the account's legacy codes; keeping them leaves them.
pub(super) async fn removing_the_other_ways_in_deletes_the_legacy_codes(backend: Backend) {
    let (database, db) = backend.open().await;
    let mut world = world(db).await;
    let legacy = LegacyCodes::default();
    install_legacy(&mut world, legacy.clone());
    seed(&world.db, 15, "proven", "active").await;
    seed(&world.db, 16, "proven", "active").await;
    seed_legacy(
        &world.db,
        &[
            (AccountId::new(15), "LEGACYCODE0001"),
            (AccountId::new(16), "LEGACYCODE0002"),
        ],
    )
    .await;
    let hash = temporary_password(&world).await;
    let (flows, _worker) = world.flows();

    assert_eq!(
        run(
            &world,
            &flows,
            15,
            &[AdminChange::TemporaryPassword(&hash, OtherWaysIn::Remove)]
        )
        .await
        .expect("batch")
        .0,
        AdminOutcome::Done
    );
    assert_eq!(
        legacy_unused(&world.db, AccountId::new(15)).await,
        0,
        "removing the other ways in deletes the legacy codes"
    );
    assert_eq!(
        legacy_unused(&world.db, AccountId::new(16)).await,
        1,
        "another account's legacy code stays"
    );
    assert_eq!(
        run(
            &world,
            &flows,
            16,
            &[AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep)]
        )
        .await
        .expect("batch")
        .0,
        AdminOutcome::Done
    );
    assert_eq!(
        legacy_unused(&world.db, AccountId::new(16)).await,
        1,
        "keeping the other ways in leaves the legacy codes"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Resetting the second factors deletes the account's legacy codes and counts as a removal even
/// when Forge's own tables hold nothing; without any, nothing happened.
pub(super) async fn a_second_factor_reset_deletes_the_legacy_codes(backend: Backend) {
    let (database, db) = backend.open().await;
    let mut world = world(db).await;
    let legacy = LegacyCodes::default();
    install_legacy(&mut world, legacy.clone());
    seed(&world.db, 15, "proven", "active").await;
    seed(&world.db, 16, "proven", "active").await;
    seed_legacy(&world.db, &[(AccountId::new(15), "LEGACYCODE0003")]).await;
    let (flows, _worker) = world.flows();

    let (outcome, done) = run(&world, &flows, 15, &[AdminChange::RemoveSecondFactor])
        .await
        .expect("the reset");
    assert_eq!(
        outcome,
        AdminOutcome::Done,
        "the legacy code was a second factor to remove"
    );
    assert_eq!(done, vec![AdminAction::RemoveSecondFactor]);
    assert_eq!(legacy_unused(&world.db, AccountId::new(15)).await, 0);

    let (outcome, done) = run(&world, &flows, 16, &[AdminChange::RemoveSecondFactor])
        .await
        .expect("nothing to remove");
    assert_eq!(outcome, AdminOutcome::NothingToDo);
    assert_eq!(done, Vec::<AdminAction>::new());
    world.db.close().await.expect("close");
    database.cleanup().await;
}
