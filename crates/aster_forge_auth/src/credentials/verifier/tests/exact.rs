//! Exact identifiers (#379): account names in a product namespace (`WebDAV` accounts), parsed by
//! the product's parser, bucketed and matched exactly as submitted.

use std::sync::Mutex;

use aster_forge_utils::reverse_dns::ReverseDns;

use super::*;
use crate::credentials::{ExactIdentifier, MAX_EXACT_IDENTIFIER_BYTES};

const WEBDAV: ReverseDns = ReverseDns::new("com.example.drive.webdav");
const SFTP: ReverseDns = ReverseDns::new("com.example.drive.sftp");

/// A product parser: its own rule (no `:`, as in a Basic user-id) before Forge's.
#[derive(Debug, Clone)]
struct ProductAccounts {
    namespace: ReverseDns,
}

impl IdentifierParser for ProductAccounts {
    type Identifier = ExactIdentifier;

    fn parse_identifier(&self, submitted: &str) -> Option<ExactIdentifier> {
        if submitted.contains(':') {
            return None;
        }
        ExactIdentifier::new(self.namespace.clone(), submitted).ok()
    }
}

fn account(id: u32, login: &str, hash: &str) -> Account {
    Account {
        id,
        login: login.into(),
        disabled: false,
        hash: Some(hash.into()),
    }
}

/// A `WebDAV` and an SFTP verifier and a login verifier on one backoff, so a shared bucket would
/// show; each looks accounts up the way a case-insensitive collation would.
struct Surfaces {
    webdav: CredentialVerifier<ProductAccounts>,
    sftp: CredentialVerifier<ProductAccounts>,
    login: CredentialVerifier<UsernamePolicy>,
    accounts: Vec<Account>,
    /// Every key a lookup was called with.
    looked_up: Arc<Mutex<Vec<String>>>,
}

async fn surfaces(threshold: u32, cache: Arc<dyn CacheBackend>, hasher_policy: u32) -> Surfaces {
    let backoff = LoginBackoff::new(
        cache,
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::new(
            crate::credentials::BackoffThreshold::try_from(u64::from(threshold)).unwrap(),
            crate::credentials::BackoffSeconds::secs::<900>(),
            crate::credentials::BackoffSeconds::secs::<2>(),
            crate::credentials::BackoffSeconds::secs::<60>(),
            roomy_bucket(),
        )
        .unwrap(),
        Arc::new(fixed(NOW)),
    );
    let hasher = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        policy(hasher_policy),
    );
    let hash = hash_password("right horse", &policy(8)).unwrap();
    let exact = |namespace| {
        CredentialVerifier::new(
            hasher.clone(),
            backoff.clone(),
            ProductAccounts { namespace },
        )
    };
    Surfaces {
        webdav: exact(WEBDAV).await.unwrap(),
        sftp: exact(SFTP).await.unwrap(),
        login: CredentialVerifier::new(hasher.clone(), backoff, UsernamePolicy::ASCII_4_TO_16)
            .await
            .unwrap(),
        accounts: vec![
            account(1, "My.Dav", &hash),
            account(2, "dav@host", &hash),
            account(3, "alice", &hash),
        ],
        looked_up: Arc::default(),
    }
}

fn memory() -> Arc<dyn CacheBackend> {
    Arc::new(MemoryCache::new(
        3_600,
        aster_forge_cache::CacheMetrics::disabled(),
    ))
}

impl Surfaces {
    async fn exact(
        &self,
        verifier: &CredentialVerifier<ProductAccounts>,
        identifier: &str,
        password: &str,
    ) -> CredentialOutcome<Account, ExactIdentifier> {
        let accounts = self.accounts.clone();
        let looked_up = Arc::clone(&self.looked_up);
        verifier
            .verify(
                CredentialAttempt {
                    identifier,
                    password,
                    source: SOURCE.parse().unwrap(),
                },
                |identifier: &ExactIdentifier| {
                    let key = identifier.login_key().to_owned();
                    let found = accounts
                        .iter()
                        .find(|account| account.login.eq_ignore_ascii_case(&key))
                        .cloned();
                    looked_up.lock().unwrap().push(key);
                    async move { Ok::<_, Infallible>(found) }
                },
            )
            .await
            .unwrap()
    }

    async fn webdav(
        &self,
        identifier: &str,
        password: &str,
    ) -> CredentialOutcome<Account, ExactIdentifier> {
        self.exact(&self.webdav, identifier, password).await
    }

    async fn login(
        &self,
        identifier: &str,
        password: &str,
    ) -> CredentialOutcome<Account, LoginIdentifier> {
        let accounts = self.accounts.clone();
        self.login
            .verify(
                CredentialAttempt {
                    identifier,
                    password,
                    source: SOURCE.parse().unwrap(),
                },
                |identifier: &LoginIdentifier| {
                    let found = accounts
                        .iter()
                        .find(|account| account.login == identifier.canonical())
                        .cloned();
                    async move { Ok::<_, Infallible>(found) }
                },
            )
            .await
            .unwrap()
    }

    fn looked_up(&self) -> Vec<String> {
        self.looked_up.lock().unwrap().clone()
    }
}

fn exact_rejected(
    outcome: &CredentialOutcome<Account, ExactIdentifier>,
) -> Option<CredentialRejectionReason> {
    match outcome {
        CredentialOutcome::Rejected(rejection) => Some(rejection.reason()),
        _ => None,
    }
}

/// Names a `UsernamePolicy` would parse as an email (`dav@host`) or refuse or lowercase (`My.Dav`)
/// are accepted as stored, and the lookup gets them as submitted; every other spelling of a stored
/// name is an unknown account, even when the lookup's collation finds the account, and still costs
/// one hash.
#[tokio::test]
async fn exact_identifiers_are_accepted_as_submitted_and_matched_byte_exactly() {
    let surfaces = surfaces(16, memory(), 8).await;
    for (identifier, id) in [("My.Dav", 1), ("dav@host", 2)] {
        let CredentialOutcome::Accepted(verified) =
            surfaces.webdav(identifier, "right horse").await
        else {
            panic!("{identifier}");
        };
        assert_eq!(verified.account().id, id);
        assert_eq!(verified.identifier().login_key(), identifier);
        assert_eq!(verified.identifier().namespace(), &WEBDAV);
        assert_eq!(
            format!("{verified:?}"),
            "VerifiedCredential { account: \"<redacted>\", identifier: \"<redacted>\", needs_rehash: false }"
        );
    }
    assert_eq!(surfaces.looked_up(), ["My.Dav", "dav@host"]);

    let spellings = [
        "my.dav", "MY.DAV", " My.Dav", "My.Dav ", "DAV@host", "dav@HOST",
    ];
    for identifier in spellings {
        let (outcome, permits) = permits(
            &surfaces.webdav.hasher,
            surfaces.webdav(identifier, "right horse"),
        )
        .await;
        assert_eq!(
            exact_rejected(&outcome),
            Some(CredentialRejectionReason::UnknownAccount),
            "{identifier:?}"
        );
        assert_eq!(permits, 1, "{identifier:?}");
    }
    // Nothing was trimmed or folded on the way to the lookup.
    assert_eq!(surfaces.looked_up()[2..], spellings);
}

/// Input the parser refuses, by Forge's rules (empty, control or format characters, over
/// `MAX_EXACT_IDENTIFIER_BYTES`) or the product's (`:`), and input over the verifier's limit have
/// no bucket: no backoff read or record, no lookup, no hash. The longest valid value is looked up.
#[tokio::test]
async fn refused_exact_identifiers_touch_no_bucket() {
    let (reads, mut read) = tokio::sync::mpsc::unbounded_channel();
    let cache: Arc<dyn CacheBackend> = Arc::new(SignallingCache {
        inner: MemoryCache::new(3_600, aster_forge_cache::CacheMetrics::disabled()),
        reads,
    });
    let surfaces = surfaces(1, cache, 8).await;
    let over = "d".repeat(MAX_EXACT_IDENTIFIER_BYTES + 1);
    let over_multibyte = format!("{}\u{E9}", "d".repeat(MAX_EXACT_IDENTIFIER_BYTES - 1));
    let over_limit = "d".repeat(DEFAULT_MAX_IDENTIFIER_BYTES.get::<usize>() + 1);
    for (identifier, reason) in [
        ("", CredentialRejectionReason::InvalidInput),
        ("dav\n", CredentialRejectionReason::MalformedIdentifier),
        ("da\tv", CredentialRejectionReason::MalformedIdentifier),
        ("\0dav", CredentialRejectionReason::MalformedIdentifier),
        ("dav\u{7F}", CredentialRejectionReason::MalformedIdentifier),
        ("dav\u{85}", CredentialRejectionReason::MalformedIdentifier),
        (
            "da\u{200B}v",
            CredentialRejectionReason::MalformedIdentifier,
        ),
        ("my:dav", CredentialRejectionReason::MalformedIdentifier),
        (
            over.as_str(),
            CredentialRejectionReason::MalformedIdentifier,
        ),
        (
            over_multibyte.as_str(),
            CredentialRejectionReason::MalformedIdentifier,
        ),
        (over_limit.as_str(), CredentialRejectionReason::InvalidInput),
    ] {
        for _ in 0..3 {
            let (outcome, permits) = permits(
                &surfaces.webdav.hasher,
                surfaces.webdav(identifier, "right horse"),
            )
            .await;
            assert_eq!(exact_rejected(&outcome), Some(reason), "{identifier:?}");
            assert_eq!(permits, 0, "{identifier:?}: no hash");
        }
    }
    assert!(read.try_recv().is_err(), "no backoff read or record");
    assert_eq!(surfaces.looked_up(), Vec::<String>::new());

    let longest = "d".repeat(MAX_EXACT_IDENTIFIER_BYTES);
    assert_eq!(
        exact_rejected(&surfaces.webdav(&longest, "right horse").await),
        Some(CredentialRejectionReason::UnknownAccount)
    );
    assert_eq!(surfaces.looked_up(), [longest]);
    assert!(read.try_recv().is_ok(), "a valid identifier has a bucket");
}

/// One backoff behind three surfaces: an exact name's failures back off only that name in that
/// namespace. The same name in another namespace, a username equal to it and another case of it
/// are other buckets.
#[tokio::test]
async fn exact_buckets_are_per_namespace_kind_and_spelling() {
    let surfaces = surfaces(3, memory(), 8).await;
    for _ in 0..3 {
        assert_eq!(
            exact_rejected(&surfaces.webdav("alice", "wrong").await),
            Some(CredentialRejectionReason::WrongPassword)
        );
    }
    assert!(matches!(
        surfaces.webdav("alice", "right horse").await,
        CredentialOutcome::Backoff {
            retry_after_seconds: 2
        }
    ));
    assert!(matches!(
        surfaces.exact(&surfaces.sftp, "alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
    assert!(matches!(
        surfaces.login("alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
    // `Alice` is another WebDAV bucket (and another account: the stored name is `alice`).
    assert_eq!(
        exact_rejected(&surfaces.webdav("Alice", "right horse").await),
        Some(CredentialRejectionReason::UnknownAccount)
    );
    // And the reverse: a username's failures leave the exact name alone.
    for _ in 0..3 {
        assert!(matches!(
            surfaces.login("alice", "wrong").await,
            CredentialOutcome::Rejected(_)
        ));
    }
    assert!(matches!(
        surfaces.login("alice", "right horse").await,
        CredentialOutcome::Backoff { .. }
    ));
    assert!(matches!(
        surfaces.exact(&surfaces.sftp, "alice", "right horse").await,
        CredentialOutcome::Accepted(_)
    ));
}

/// The backoff escalates and resets for an exact name exactly as for a username, and an outdated
/// work factor is reported for rehashing.
#[tokio::test]
async fn exact_backoff_and_rehash_follow_the_login_flow() {
    let surfaces = surfaces(3, memory(), 16).await;
    for _ in 0..2 {
        assert!(exact_rejected(&surfaces.webdav("My.Dav", "wrong").await).is_some());
    }
    let CredentialOutcome::Accepted(accepted) = surfaces.webdav("My.Dav", "right horse").await
    else {
        panic!("accepted below the threshold");
    };
    assert!(accepted.needs_rehash(), "stored with m=8, policy m=16");
    // The acceptance reset the bucket: two more failures stay below the threshold.
    for _ in 0..2 {
        assert_eq!(
            exact_rejected(&surfaces.webdav("My.Dav", "wrong").await),
            Some(CredentialRejectionReason::WrongPassword)
        );
    }
    assert_eq!(
        exact_rejected(&surfaces.webdav("My.Dav", "wrong").await),
        Some(CredentialRejectionReason::WrongPassword),
        "the threshold failure is still answered"
    );
    assert!(matches!(
        surfaces.webdav("My.Dav", "right horse").await,
        CredentialOutcome::Backoff {
            retry_after_seconds: 2
        }
    ));
}
