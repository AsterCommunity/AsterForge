//! The session version, the rehash, and deleted accounts against every read.

use aster_forge_auth::accounts::LoginAccount;
use aster_forge_auth::credentials::{
    Admission, CredentialAttempt, CredentialOutcome, CredentialVerifier, LoginBackoff,
    PasswordHashConcurrency, PasswordHashRuntime,
};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_validation::identity::login::LoginIdentifier;

use super::*;

/// A transaction that fails after the store wrote.
#[derive(Debug, thiserror::Error)]
enum LaterStep {
    #[error("store")]
    Store(#[from] AccountStoreError),
    #[error("transaction")]
    Transaction(#[from] aster_forge_db::DbError),
    #[error("a later step failed")]
    Failed,
}

fn login(text: &str) -> LoginIdentifier {
    LoginIdentifier::parse(text, &POLICY).expect("login")
}

/// "Sign out everywhere" advances the version in the held row and in `Held::account`, and ends
/// every session and first factor of the old version; a bump that rolls back changes nothing.
pub(super) async fn bumping_the_session_version_ends_sessions(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let session = session_of(&db, &alice, T0).await;
    let factor = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);

    let rolled_back = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(mut held) = store.lock(auth, alice.id()).await? else {
            panic!("alice is live");
        };
        store.bump_session_version(&mut held).await?;
        Err::<(), _>(LaterStep::Failed)
    })
    .await;
    assert!(matches!(rolled_back, Err(LaterStep::Failed)));
    assert!(
        in_session(&db, &store, &session, Recency::Any)
            .await
            .is_some()
    );

    let (returned, held_version) = with_transaction(&AuthConnection::new(&db), async |auth| {
        let SessionLock::Held(held) = store.lock_session(auth, &session, Recency::Any).await?
        else {
            panic!("a live session");
        };
        let mut held = held.into_held().advance::<aster_forge_auth::stage::Token>();
        let returned = store.bump_session_version(&mut held).await?;
        Ok::<_, AccountStoreError>((returned, held.account().session_version()))
    })
    .await
    .expect("bump at a later stage");
    assert_eq!(returned.value(), 2);
    assert_eq!(held_version, returned, "the held row is updated");
    let current = store
        .find_in(&db, alice.id())
        .await
        .expect("find")
        .expect("alice");
    assert_eq!(current.session_version(), returned, "committed");
    assert_eq!(in_session(&db, &store, &session, Recency::Any).await, None);
    assert_eq!(signed_in(&db, &store, &factor).await, None);
    bump(&db, &store, alice.id()).await;
    assert_eq!(
        store
            .find_in(&db, alice.id())
            .await
            .expect("find")
            .expect("alice")
            .session_version()
            .value(),
        3,
        "never reused"
    );
    close(database, db).await;
}

/// A session version that cannot advance is refused, and nothing is written; the stored
/// maximum itself still reads.
pub(super) async fn an_exhausted_session_version_is_refused(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET session_version = {} WHERE id = {}",
            i64::MAX,
            alice.id()
        ),
    )
    .await;
    let outcome = with_transaction(&AuthConnection::new(&db), async |auth| {
        let AccountLock::Held(mut held) = store.lock(auth, alice.id()).await? else {
            panic!("alice is live");
        };
        store.bump_session_version(&mut held).await
    })
    .await;
    assert!(
        matches!(
            outcome,
            Err(AccountStoreError::SessionVersionExhausted { account }) if account == alice.id()
        ),
        "{outcome:?}"
    );
    assert_eq!(
        store
            .find_in(&db, alice.id())
            .await
            .expect("find")
            .expect("alice")
            .session_version()
            .value(),
        i64::MAX.unsigned_abs(),
    );
    close(database, db).await;
}

/// An admitted login's hash replacement ([`LoginStore::replace_hash`]) writes only while the
/// hash is the one the login read, outside any transaction: a stale login, a password changed
/// meanwhile, an account without a password or a deleted one write nothing.
pub(super) async fn the_hash_replacement_compares_the_old_hash(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let stale = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    let stronger = hash("pw").await;
    LoginStore::replace_hash(&store, &stale, &stronger)
        .await
        .expect("replace");
    assert_eq!(
        stored_hash(&db, alice.id()).await.as_deref(),
        Some(stronger.as_str())
    );
    let again = hash("pw").await;
    LoginStore::replace_hash(&store, &stale, &again)
        .await
        .expect("replace");
    assert_eq!(
        stored_hash(&db, alice.id()).await.as_deref(),
        Some(stronger.as_str()),
        "not overwritten"
    );
    let current = store
        .find_login_in(&db, &login("alice@example.com"))
        .await
        .expect("find")
        .expect("alice");
    assert_eq!(
        store.find_in(&db, alice.id()).await.expect("find"),
        Some(alice.clone()),
        "sessions stay"
    );
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET password_hash = NULL WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    LoginStore::replace_hash(&store, &current, &again)
        .await
        .expect("replace");
    let without = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    assert!(!without.account().has_password());
    LoginStore::replace_hash(&store, &without, &again)
        .await
        .expect("replace");
    assert_eq!(stored_hash(&db, alice.id()).await, None);

    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let bobs = store
        .find_login_in(&db, &login("bobby"))
        .await
        .expect("find")
        .expect("bob");
    let before = stored_hash(&db, bob.id()).await;
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET deleted_at = updated_at WHERE id = {}",
            bob.id()
        ),
    )
    .await;
    LoginStore::replace_hash(&store, &bobs, &again)
        .await
        .expect("replace");
    assert_eq!(stored_hash(&db, bob.id()).await, before);
    close(database, db).await;
}

/// The admission of a password login ([`LoginStore::refusal`]) is the locked sign-in's rule, on
/// the account as the login read it. The lookup (`find_login_in`) finds only accounts that may
/// sign in, so the refusal a login meets is a due access review: admitted before, refused as
/// `AccessReviewInProgress` once a reset made the review due, before any hash.
pub(super) async fn the_admission_is_the_sign_in_rule(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let read = async || {
        store
            .find_login_in(&db, &login("alice"))
            .await
            .expect("find")
            .expect("alice")
    };
    assert_eq!(store.refusal(&read().await).await.expect("decide"), None);
    execute(
        &db,
        &format!(
            "UPDATE {TABLE} SET access_review_due = TRUE WHERE id = {}",
            alice.id()
        ),
    )
    .await;
    assert_eq!(
        store.refusal(&read().await).await.expect("decide"),
        Some(Reason::AccessReviewInProgress)
    );
    close(database, db).await;
}

/// The verifier the admission tests upgrade to: hashing at m=16 (the stored hashes are m=8).
async fn stronger() -> (
    PasswordHashRuntime,
    CredentialVerifier<aster_forge_validation::identity::username::UsernamePolicy>,
) {
    let runtime = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(16, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    );
    let verifier = CredentialVerifier::new(runtime.clone(), LoginBackoff::disabled(), POLICY)
        .await
        .expect("verifier");
    (runtime, verifier)
}

/// The admission of `identifier`'s login with its right `password`, by `verifier`.
async fn admit_login(
    verifier: &CredentialVerifier<aster_forge_validation::identity::username::UsernamePolicy>,
    store: &AccountStore,
    db: &DatabaseConnection,
    identifier: &str,
    password: &str,
) -> Admission<LoginAccount, LoginIdentifier, Reason> {
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier,
                password,
                source: aster_forge_utils::net::TrustedProxies::default()
                    .client_address("192.0.2.1".parse().expect("address"), []),
            },
            |identifier: &LoginIdentifier| {
                let (store, db, identifier) = (store.clone(), db.clone(), identifier.clone());
                async move { store.find_login_in(&db, &identifier).await }
            },
        )
        .await
        .expect("verify");
    let CredentialOutcome::Accepted(accepted) = outcome else {
        panic!("the right password: {outcome:?}");
    };
    verifier.admit(accepted, store).await.expect("admit")
}

/// Admitting `identifier`'s login of account `id` (its row's hash at m=8) replaces the row's hash
/// by one of the same `password` at m=16, current.
async fn upgrades(
    db: &DatabaseConnection,
    store: &AccountStore,
    id: AccountId,
    identifier: &str,
    password: &str,
) {
    let (runtime, verifier) = stronger().await;
    let stored = stored_hash(db, id).await.expect("a hash");
    assert!(stored.contains("$m=8,"), "{stored}");
    let admission = admit_login(&verifier, store, db, identifier, password).await;
    let Admission::Admitted(admitted) = admission else {
        panic!("{admission:?}");
    };
    assert_eq!(admitted.account().account().id(), id);
    let upgraded = stored_hash(db, id).await.expect("a hash");
    assert!(upgraded.contains("$m=16,"), "{upgraded}");
    let check = runtime
        .verify_password(password, &upgraded)
        .await
        .expect("verify");
    assert!(
        check.is_valid() && !check.needs_rehash(),
        "{identifier}: now current"
    );
}

/// The admission end to end on the account table (#801): a hash stored at m=8, verified under a
/// verifier at m=16 and admitted, is replaced in the row by one of the same password at m=16. A
/// login whose access review is due is refused in the same setup, its row untouched.
pub(super) async fn an_admitted_login_upgrades_its_row(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let stored = stored_hash(&db, alice.id()).await.expect("a hash");
    let review = |due: bool| {
        format!(
            "UPDATE {TABLE} SET access_review_due = {due} WHERE id = {}",
            alice.id()
        )
    };
    execute(&db, &review(true)).await;
    let (_, verifier) = stronger().await;
    let admission = admit_login(&verifier, &store, &db, "alice", "pw").await;
    assert!(
        matches!(
            admission,
            Admission::Refused(Reason::AccessReviewInProgress)
        ),
        "{admission:?}"
    );
    assert_eq!(
        stored_hash(&db, alice.id()).await.as_deref(),
        Some(stored.as_str()),
        "a refused login writes nothing"
    );
    execute(&db, &review(false)).await;
    upgrades(&db, &store, alice.id(), "alice", "pw").await;
    close(database, db).await;
}

/// A non-ASCII password is upgraded as an ASCII one: admitted, the row's hash is one of the same
/// characters at the current policy.
pub(super) async fn a_non_ascii_password_upgrades_its_row(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let password = "pässwörd-密码好";
    let nadia = create(
        &db,
        &store,
        NewAccount {
            username: &name("nadia"),
            email: &address("nadia@example.com"),
            password: &aster_forge_auth::accounts::test_support::new_password_hash(
                hash(password).await,
            ),
            must_change_password: false,
            status: aster_forge_auth::accounts::AccountStatus::Active,
        },
    )
    .await
    .account();
    upgrades(&db, &store, nadia.id(), "nadia", password).await;
    close(database, db).await;
}

/// No lookup, lock or write sees a deleted account: it is unknown to each. Only `any_ever_in`
/// counts it, its username stays taken, and its address is free.
pub(super) async fn a_deleted_account_is_invisible_to_every_read(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    assert!(!store.any_ever_in(&db).await.expect("any"));
    let alice = alice(&db, &store).await;
    let session = session_of(&db, &alice, T0).await;
    let login_before = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    mark_deleted(&db, alice.id()).await;

    assert_eq!(store.find_in(&db, alice.id()).await.expect("find"), None);
    assert_eq!(
        store
            .find_public_in(&db, alice.public_id())
            .await
            .expect("find"),
        None
    );
    for text in ["alice", "alice@example.com"] {
        assert!(
            store
                .find_login_in(&db, &login(text))
                .await
                .expect("find")
                .is_none(),
            "{text}"
        );
    }
    assert_eq!(locked(&db, &store, alice.id()).await, None);
    let deleted = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);
    assert_eq!(
        signed_in(&db, &store, &deleted).await,
        None,
        "a first factor of the deleted account"
    );
    for recency in [Recency::Any, Recency::Recent] {
        assert_eq!(in_session(&db, &store, &session, recency).await, None);
    }
    let before = stored_hash(&db, alice.id()).await;
    LoginStore::replace_hash(&store, &login_before, &hash("pw").await)
        .await
        .expect("replace");
    assert_eq!(
        stored_hash(&db, alice.id()).await,
        before,
        "nothing replaced"
    );
    assert!(
        store.any_ever_in(&db).await.expect("any"),
        "first-run setup is not offered again"
    );

    assert!(matches!(
        create_with(&db, &store, "alice", "new@example.com").await,
        Made::UsernameTaken
    ));
    let successor = create_with(&db, &store, "alicia", "alice@example.com")
        .await
        .account();
    assert_ne!(successor.id(), alice.id(), "ids are never reused");
    assert_eq!(
        store
            .find_login_in(&db, &login("alice@example.com"))
            .await
            .expect("find")
            .map(|found| found.account().id()),
        Some(successor.id()),
        "the address belongs to the new account"
    );
    close(database, db).await;
}

/// The hash replacement waits for a password change that holds the account, then sees the
/// committed hash and writes nothing: the new password is never undone. `PostgreSQL` and `MySQL` only, where the
/// conditional update waits on the row lock, seen in their lock-wait views.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_hash_replacement_waits_for_a_password_change(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let stale = store
        .find_login_in(&db, &login("alice"))
        .await
        .expect("find")
        .expect("alice");
    let mut connections = independent_connections(&database, 2).await;
    let waiter = connections.pop().expect("waiter");
    let observed = Session::of(&waiter)
        .await
        .expect("session")
        .expect("not SQLite");
    let holder = connections.pop().expect("holder");
    let waiting = ready_store(&waiter, Arc::new(ManualClock::new(at(T0)))).await;
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {TABLE} SET password_hash = 'changed' WHERE id = {}",
            alice.id()
        ))
        .await
        .expect("an uncommitted password change");
    let stronger = hash("pw").await;
    let mut rehashing =
        tokio::spawn(async move { LoginStore::replace_hash(&waiting, &stale, &stronger).await });
    wait_for_lock_waiter(&db, &[observed], &mut rehashing, "the rehash waits").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit the change");
    rehashing.await.expect("task").expect("replace");
    assert_eq!(
        stored_hash(&db, alice.id()).await.as_deref(),
        Some("changed")
    );
    holder.close().await.expect("close");
    waiter.close().await.expect("close");
    close(database, db).await;
}
