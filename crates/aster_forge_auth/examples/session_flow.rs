//! A session's life on a `SQLite` database, the path every product takes: migrate, create an
//! account, sign in (a first factor, then the second-factor step), issue the session, check a
//! request against it, refresh it, sign it out.

use std::error::Error;
use std::sync::Arc;

use aster_forge_auth::AuthConnection;
use aster_forge_auth::accounts::{
    AccountStore, Created, NewAccount, NewStanding, RegistrationWindow,
};
use aster_forge_auth::credentials::{PasswordHashConcurrency, PasswordHashRuntime};
use aster_forge_auth::sessions::SessionLock;
use aster_forge_auth::sessions::{
    LiveRequest, Recency, Refresh, SessionProof, SessionTokens, Sessions,
};
use aster_forge_auth::sign_in::SignInLock;
use aster_forge_auth::sign_in::{
    FirstFactor, NoSecondFactors, PasskeyVerification, SecondFactorInput,
};
use aster_forge_auth::stage::Mfa;
use aster_forge_auth::tokens::{
    JwtDomain, JwtKey, JwtLeeway, JwtSigner, JwtVerifier, RandomIdSource, TokenLifetime,
    TokenLifetimes,
};
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::time::{SystemClock, TimeSource};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm_migration::prelude::*;

/// A product without migrations of its own.
struct Product;

impl MigratorTrait for Product {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

const LIFETIMES: TokenLifetimes = TokenLifetimes {
    access: TokenLifetime::secs::<900>(),
    refresh: TokenLifetime::secs::<604_800>(),
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::sqlite("session-flow-example");
    let db = database.connect().await;
    // The process's one time source, built once at startup (#443).
    let source: Arc<dyn TimeSource> = Arc::new(SystemClock);
    let ready = run_product_migrations::<Product>(
        &db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &MigrationLockOptions::new("session-flow-example"),
        aster_forge_db::clock::Clock::new(source.clone()),
    )
    .await?;
    let accounts = AccountStore::connect_with(&ready, RegistrationWindow::secs::<86400>())?;
    let key = JwtKey::hmac([42; 32])?; // A product loads a dedicated random signing key.
    let domain = JwtDomain::new("product", "local-web")?;
    let sessions = Sessions::connect(
        &ready,
        SessionTokens::new(
            JwtSigner::new(key.clone(), domain.clone(), Arc::new(RandomIdSource)),
            JwtVerifier::new(key, domain, JwtLeeway::secs::<0>(), source),
        )?, // A signer and verifier that disagree refuse to start.
    )
    .await?;
    let no_second = NoSecondFactors::connect(&ready).await?;

    // An account.
    let username = UsernamePolicy::ASCII_4_TO_16.parse("alice")?;
    let email = NormalizedEmail::parse("alice@example.com")?;
    let password = PasswordHashRuntime::new(PasswordHashConcurrency::new::<1>())
        .hash_password("correct horse")
        .await?;
    let alice = with_transaction(&AuthConnection::new(&db), async |auth| {
        let created = accounts
            .create(
                auth,
                NewAccount {
                    username: &username,
                    email: &email,
                    password: &password,
                    standing: NewStanding::Assumed,
                    must_change_password: false,
                },
            )
            .await?;
        let Created::Held(held) = created else {
            return Err("taken".into());
        };
        Ok::<_, Box<dyn Error>>(held.account().clone())
    })
    .await?;

    // Sign in: here a passkey the product verified with user verification (both factors); a
    // password comes from the `CredentialVerifier`.
    let factor = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);
    let issued = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            return Err("refused".into());
        };
        let Some(signed_in) = no_second
            .sign_in(pending.advance::<Mfa>(), SecondFactorInput::None)
            .await?
        else {
            return Err("a second factor is needed".into());
        };
        let (_held, issued) = sessions.issue_in(signed_in, LIFETIMES).await?;
        // The product inserts its per-session extras (address, user agent) keyed by
        // `issued.session()` here, in the same transaction.
        Ok::<_, Box<dyn Error>>(issued)
    })
    .await?;
    let tokens = issued.into_tokens();

    // A request: the access token against its live session, then a proof.
    let live: LiveRequest = sessions
        .live(&tokens.access_token)
        .await?
        .ok_or("the session is live")?;
    let proof = SessionProof::new(&live)?;
    let held_again = with_transaction(&AuthConnection::new(&db), async |auth| {
        Ok::<_, Box<dyn Error>>(matches!(
            accounts.lock_session(auth, &proof, Recency::Recent).await?,
            SessionLock::Held(..)
        ))
    })
    .await?;
    assert!(held_again, "a fresh sign-in is recent");

    // Refresh: a new pair on the same session.
    let Refresh::Rotated(rotated) = sessions.refresh(&tokens.refresh_token, LIFETIMES).await?
    else {
        return Err("the refresh rotates".into());
    };
    let rotated = rotated.into_tokens();

    // Sign out: the session's row is revoked, and its tokens stop at the next request.
    with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held) = accounts.lock_session(auth, &proof, Recency::Any).await?
        else {
            return Err("live".into());
        };
        sessions.sign_out_in(&held).await?;
        Ok::<_, Box<dyn Error>>(())
    })
    .await?;
    assert!(sessions.live(&rotated.access_token).await?.is_none());

    db.close().await?;
    database.cleanup().await;
    Ok(())
}
