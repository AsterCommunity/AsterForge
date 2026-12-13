//! The admission of a verified login (#801): the store decides first, a refusal hashes nothing,
//! and an outdated hash is replaced only for an admitted login, with the password that verified.

use std::sync::Mutex;

use super::*;
use crate::credentials::{Admission, LoginStore, PasswordHash};

/// A store of the test accounts: a disabled account is refused, and each replaced hash recorded.
#[derive(Default)]
struct Store {
    replaced: Mutex<Vec<(u32, String)>>,
}

impl LoginStore<Account> for Store {
    type Refusal = &'static str;
    type Error = Infallible;

    fn refusal(
        &self,
        account: &Account,
    ) -> impl std::future::Future<Output = Result<Option<&'static str>, Infallible>> + Send {
        std::future::ready(Ok(account.disabled.then_some("disabled")))
    }

    fn replace_hash(
        &self,
        account: &Account,
        new: &PasswordHash,
    ) -> impl std::future::Future<Output = Result<(), Infallible>> + Send {
        self.replaced
            .lock()
            .unwrap()
            .push((account.id, new.as_str().to_owned()));
        std::future::ready(Ok(()))
    }
}

/// A verifier hashing at `memory_kib`, without a backoff.
async fn verifier(memory_kib: u32) -> CredentialVerifier<UsernamePolicy> {
    CredentialVerifier::new(
        PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(memory_kib)),
        LoginBackoff::disabled(),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await
    .unwrap()
}

/// Alice, enabled, with "right horse" stored at m=8.
fn alice() -> Account {
    Account {
        id: 1,
        login: "alice".into(),
        disabled: false,
        hash: Some(hash_password("right horse", &policy(8)).unwrap()),
    }
}

/// Dora, disabled, with the same password.
fn dora() -> Account {
    Account {
        id: 2,
        login: "dora".into(),
        disabled: true,
        ..alice()
    }
}

/// The verified login of `account` with its right password.
async fn accepted(
    verifier: &CredentialVerifier<UsernamePolicy>,
    account: Account,
) -> VerifiedCredential<Account, LoginIdentifier> {
    let identifier = account.login.clone();
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier: &identifier,
                password: "right horse",
                source: client(SOURCE),
            },
            |_: &LoginIdentifier| async move { Ok::<_, Infallible>(Some(account)) },
        )
        .await
        .unwrap();
    let CredentialOutcome::Accepted(accepted) = outcome else {
        panic!("{outcome:?}");
    };
    accepted
}

/// What admitting `accepted` through `store` decided, and how many hashes it ran (counted at the
/// hash budget's permit).
async fn admit(
    verifier: &CredentialVerifier<UsernamePolicy>,
    accepted: VerifiedCredential<Account, LoginIdentifier>,
    store: &Arc<Store>,
) -> (Admission<Account, LoginIdentifier, &'static str>, usize) {
    let scenario = Scenario::new();
    let permit = scenario.arm(PERMIT_ACQUIRED).unwrap();
    permit.pass(usize::MAX);
    let (verifier, store) = (verifier.clone(), Arc::clone(store));
    let admission = scenario
        .spawn("admit", async move {
            verifier.admit(accepted, store.as_ref()).await.unwrap()
        })
        .join()
        .await
        .unwrap();
    (admission, permit.hits())
}

/// An admitted login whose hash is outdated (m=8 under a policy of m=16) stores a new hash of the
/// password that verified, at the current policy, and hands the account out.
#[tokio::test]
async fn an_admitted_login_replaces_an_outdated_hash() {
    let verifier = verifier(16).await;
    let store = Arc::new(Store::default());
    let accepted = accepted(&verifier, alice()).await;
    let (admission, hashes) = admit(&verifier, accepted, &store).await;
    let Admission::Admitted(admitted) = admission else {
        panic!("{admission:?}");
    };
    assert_eq!(admitted.account().id, 1);
    assert_eq!(hashes, 1, "one hash: the new one");
    let replaced = store.replaced.lock().unwrap().clone();
    let [(1, new)] = replaced.as_slice() else {
        panic!("{replaced:?}");
    };
    let check = PasswordHashRuntime::with_policy(PasswordHashConcurrency::new::<1>(), policy(16))
        .verify_password("right horse", new)
        .await
        .unwrap();
    assert!(
        check.is_valid() && !check.needs_rehash(),
        "the verified password, now current"
    );
}

/// A refused login hashes nothing and writes nothing, its hash outdated or not: a refused
/// account's right password costs what a wrong one does.
#[tokio::test]
async fn a_refused_admission_never_hashes_or_writes() {
    for memory_kib in [8, 16] {
        let verifier = verifier(memory_kib).await;
        let store = Arc::new(Store::default());
        let accepted = accepted(&verifier, dora()).await;
        let (admission, hashes) = admit(&verifier, accepted, &store).await;
        assert!(
            matches!(admission, Admission::Refused("disabled")),
            "{admission:?}"
        );
        assert_eq!(hashes, 0, "m={memory_kib}: no hash");
        assert!(store.replaced.lock().unwrap().is_empty());
    }
}

/// A current hash is kept: the admission hashes nothing and writes nothing.
#[tokio::test]
async fn a_current_hash_is_kept() {
    let verifier = verifier(8).await;
    let store = Arc::new(Store::default());
    let accepted = accepted(&verifier, alice()).await;
    let (admission, hashes) = admit(&verifier, accepted, &store).await;
    assert!(matches!(admission, Admission::Admitted(_)), "{admission:?}");
    assert_eq!(hashes, 0);
    assert!(store.replaced.lock().unwrap().is_empty());
}
