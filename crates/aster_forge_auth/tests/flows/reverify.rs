//! What a live account can give to confirm in place who it is (`AccountFlows::reverify_methods`):
//! the factor to offer, or that only signing in again through a linked external provider can
//! confirm it.

#[cfg(feature = "mfa")]
use super::admin::administer;
use super::admin::find_account;
#[cfg(feature = "mfa")]
use super::password_others::with_totp;
use super::*;
#[cfg(feature = "mfa")]
use aster_forge_auth::flows::AdminOutcome;
use aster_forge_auth::flows::{FlowError, ReverifyMethods};

/// Gives `id` a local password (the row's hash is all `has_password` reads).
async fn set_password(world: &World, id: i64) {
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET password_hash = 'a password hash' WHERE id = {id}"
        ))
        .await
        .expect("password");
}

/// Links one external identity of `subject` to `account` (the table is Forge's; the kernel is
/// its only writer in production).
#[cfg(feature = "external")]
async fn set_external_identity(world: &World, account: i64, subject: &str) {
    world
        .db
        .execute_sql(&format!(
            "INSERT INTO aster_forge_external_auth_identities \
             (account_id, provider_id, identity_namespace, subject, created_at, updated_at) \
             VALUES ({account}, 1, 'https://idp.example', '{subject}', \
             '2026-01-01 00:00:00', '2026-01-01 00:00:00')"
        ))
        .await
        .expect("identity");
}

/// The method `reverify_methods` answers for account `id` now.
async fn methods(world: &World, flows: &AccountFlows<Hooks>, id: i64) -> ReverifyMethods {
    flows
        .reverify_methods(&find_account(world, id).await)
        .await
        .expect("methods")
}

/// The factors an account has decide the method: the local password while password sign-in is
/// enabled before a passkey the product reports; without an in-place factor a linked external
/// provider is the way to sign in again, and without that there is nothing. Toggling each fact
/// flips the answer back and forth; the helper says whether the account confirms in place.
pub(super) async fn reverify_methods_report_the_factor_to_offer(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    for id in [1, 2, 3, 4, 5] {
        seed(&world.db, id, "assumed", "active").await;
    }
    assert_eq!(
        methods(&world, &flows, 1).await,
        ReverifyMethods::Unavailable,
        "no factor yet"
    );
    assert!(!ReverifyMethods::Unavailable.confirms_in_place());
    assert!(!ReverifyMethods::ProviderOnly.confirms_in_place());

    // The local password, while password sign-in is enabled.
    set_password(&world, 1).await;
    assert_eq!(methods(&world, &flows, 1).await, ReverifyMethods::Password);
    assert!(ReverifyMethods::Password.confirms_in_place());
    flows.set_policy(policy(PasswordSignIn::Disabled));
    assert_eq!(
        methods(&world, &flows, 1).await,
        ReverifyMethods::Unavailable,
        "password sign-in off: the password does not confirm in place"
    );
    // A passkey is reported by the product, not Forge.
    world
        .hooks
        .0
        .passkeys
        .lock()
        .expect("passkeys")
        .insert(AccountId::new(1));
    assert_eq!(
        methods(&world, &flows, 1).await,
        ReverifyMethods::Passkey,
        "the passkey while password sign-in is off"
    );
    assert!(ReverifyMethods::Passkey.confirms_in_place());
    flows.set_policy(policy(PasswordSignIn::Enabled));
    assert_eq!(
        methods(&world, &flows, 1).await,
        ReverifyMethods::Password,
        "the password before the passkey"
    );
    world
        .hooks
        .0
        .passkeys
        .lock()
        .expect("passkeys")
        .insert(AccountId::new(2));
    assert_eq!(
        methods(&world, &flows, 2).await,
        ReverifyMethods::Passkey,
        "a passkey alone"
    );

    #[cfg(feature = "external")]
    {
        set_external_identity(&world, 3, "s3").await;
        assert_eq!(
            methods(&world, &flows, 3).await,
            ReverifyMethods::ProviderOnly,
            "no in-place factor, a linked provider"
        );
        world
            .hooks
            .0
            .passkeys
            .lock()
            .expect("passkeys")
            .insert(AccountId::new(3));
        assert_eq!(
            methods(&world, &flows, 3).await,
            ReverifyMethods::Passkey,
            "a passkey before the provider"
        );
        set_external_identity(&world, 4, "s4").await;
        set_password(&world, 4).await;
        assert_eq!(
            methods(&world, &flows, 4).await,
            ReverifyMethods::Password,
            "the password before the provider"
        );
        set_external_identity(&world, 5, "s5").await;
        assert_eq!(
            methods(&world, &flows, 5).await,
            ReverifyMethods::ProviderOnly
        );
        world
            .db
            .execute_sql("DELETE FROM aster_forge_external_auth_identities WHERE account_id = 5")
            .await
            .expect("unlink");
        assert_eq!(
            methods(&world, &flows, 5).await,
            ReverifyMethods::Unavailable,
            "the provider gone: nothing confirms"
        );
    }

    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An active TOTP is offered first: its code alone confirms in place, whatever else the account
/// has (before the password and a passkey); once removed, the next in-place factor answers.
#[cfg(feature = "mfa")]
pub(super) async fn an_active_totp_is_offered_before_other_factors(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    for id in [1, 2] {
        seed(&world.db, id, "assumed", "active").await;
    }
    let (flows, _worker) = world.flows();
    set_password(&world, 1).await;
    for id in [1, 2] {
        world
            .hooks
            .0
            .passkeys
            .lock()
            .expect("passkeys")
            .insert(AccountId::new(id));
    }
    assert_eq!(
        methods(&world, &flows, 2).await,
        ReverifyMethods::Passkey,
        "a passkey before any TOTP"
    );
    with_totp(&world, 1).await;
    assert_eq!(
        methods(&world, &flows, 1).await,
        ReverifyMethods::Totp,
        "an active TOTP before the password and the passkey"
    );
    assert!(ReverifyMethods::Totp.confirms_in_place());
    with_totp(&world, 2).await;
    assert_eq!(
        methods(&world, &flows, 2).await,
        ReverifyMethods::Totp,
        "an active TOTP before the passkey"
    );
    assert_eq!(
        Box::pin(administer(
            &world,
            &flows,
            1,
            AdminChange::RemoveSecondFactor
        ))
        .await,
        (AdminOutcome::Done, true),
        "the removal mails its notice"
    );
    assert_eq!(
        methods(&world, &flows, 1).await,
        ReverifyMethods::Password,
        "the TOTP gone: the password answers again"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A product hook that cannot read its passkey rows fails the call: the product returns the
/// error as a hook failure, not a guessed method.
pub(super) async fn a_passkey_lookup_error_propagates(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    world.hooks.0.fail_passkey.store(true, Ordering::SeqCst);
    let (flows, _worker) = world.flows();
    let error = flows
        .reverify_methods(&find_account(&world, 1).await)
        .await
        .expect_err("the hook failed");
    assert!(matches!(error, FlowError::Hook(_)), "{error:?}");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
