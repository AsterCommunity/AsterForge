//! RFC 4918 §6.4 and §7.5: a request may change what a lock protects only if its `If` header is
//! true, it submitted the lock's token, and its authenticated principal created the lock.

use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavFileSystem, DavIfEvaluationError, DavLock,
    DavLockAcquireRequest, DavLockAcquireResult, DavLockEnforcementError, DavLockError,
    DavLockRemoval, DavLockRenewal, DavLockSystem, DavMetaData, DavMethod, DavMutationCredentials,
    DavPath, DavPrincipal, DavPrincipalId, DavProtocolErrorKind, DavRequestHead, DavRequestOrigin,
    FsError, FsFuture, LsFuture, enforce_parent_unlocked, enforce_unlocked, parse_if_header,
    refresh_lock, resolve_mutation_credentials, unlock,
};
use futures::executor::block_on;
use http::{HeaderMap, HeaderValue};

const ALICE: &str = "alice";
const BOB: &str = "bob";
const TOKEN: &str = "urn:uuid:alice-lock";

/// Every method that changes a resource, and so needs the tokens of the locks it meets.
const MUTATING_METHODS: [DavMethod; 8] = [
    DavMethod::Put,
    DavMethod::Patch,
    DavMethod::Mkcol,
    DavMethod::Proppatch,
    DavMethod::Copy,
    DavMethod::Move,
    DavMethod::Delete,
    DavMethod::Lock,
];

struct NoFiles;

impl DavFileSystem for NoFiles {
    fn metadata<'a>(&'a self, _path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        Box::pin(async { Err(FsError::NotFound) })
    }

    fn create_dir<'a>(
        &'a self,
        _path: &'a DavPath,
        _credentials: DavMutationCredentials,
    ) -> FsFuture<'a, ()> {
        Box::pin(async { Err(FsError::GeneralFailure) })
    }
}

/// Holds locks and records which of them were changed.
#[derive(Default)]
struct Locks {
    locks: Vec<DavLock>,
    /// The principal the product lets remove other principals' locks.
    administrator: Option<&'static str>,
    failing: bool,
    removed: Mutex<Vec<String>>,
    refreshed: Mutex<Vec<String>>,
}

impl Locks {
    fn new(locks: Vec<DavLock>) -> Self {
        Self {
            locks,
            ..Self::default()
        }
    }

    fn covering(&self, path: &DavPath) -> Result<Vec<DavLock>, DavBackendError> {
        if self.failing {
            return Err(DavBackendError::new(DavBackendErrorKind::Internal));
        }
        Ok(self
            .locks
            .iter()
            .filter(|lock| lock.covers(path))
            .cloned()
            .collect())
    }

    fn removed(&self) -> Vec<String> {
        self.removed.lock().unwrap().clone()
    }

    fn refreshed(&self) -> Vec<String> {
        self.refreshed.lock().unwrap().clone()
    }
}

impl DavLockSystem for Locks {
    fn lock<'a>(
        &'a self,
        _request: DavLockAcquireRequest<'a>,
    ) -> LsFuture<'a, Result<DavLockAcquireResult, DavLockError>> {
        Box::pin(async { Err(DavLockError::Backend) })
    }

    fn unlock<'a>(&'a self, removal: DavLockRemoval<'a>) -> LsFuture<'a, Result<(), DavLockError>> {
        self.removed
            .lock()
            .unwrap()
            .push(removal.token().to_owned());
        Box::pin(async { Ok(()) })
    }

    fn refresh<'a>(
        &'a self,
        renewal: DavLockRenewal<'a>,
        _timeout: Option<Duration>,
    ) -> LsFuture<'a, Result<DavLock, DavLockError>> {
        self.refreshed
            .lock()
            .unwrap()
            .push(renewal.token().to_owned());
        let lock = self
            .locks
            .iter()
            .find(|lock| lock.token == renewal.token() && lock.covers(renewal.path()))
            .cloned();
        Box::pin(async { lock.ok_or(DavLockError::TokenMismatch) })
    }

    fn may_remove_lock<'a>(
        &'a self,
        principal: &'a DavPrincipalId,
        _lock: &'a DavLock,
    ) -> LsFuture<'a, Result<bool, DavBackendError>> {
        Box::pin(async move { Ok(self.administrator == Some(principal.as_str())) })
    }

    fn discover(&self, path: &DavPath) -> LsFuture<'_, Result<Vec<DavLock>, DavBackendError>> {
        let locks = self.covering(path);
        Box::pin(async { locks })
    }

    fn discover_members<'a>(
        &'a self,
        _collection: &'a DavPath,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>> {
        Box::pin(async { Err(DavBackendError::new(DavBackendErrorKind::Unsupported)) })
    }

    fn conflicting_locks(
        &self,
        path: &DavPath,
        _deep: bool,
    ) -> LsFuture<'_, Result<Vec<DavLock>, DavBackendError>> {
        let locks = self.covering(path);
        Box::pin(async { locks })
    }

    fn delete(&self, _path: &DavPath) -> LsFuture<'_, Result<(), DavLockError>> {
        Box::pin(async { Ok(()) })
    }
}

fn path(value: &str) -> DavPath {
    DavPath::new(value).expect("path")
}

fn id(value: &str) -> DavPrincipalId {
    DavPrincipalId::new(value).expect("principal id")
}

fn principal(value: &str) -> DavPrincipal {
    DavPrincipal::Authenticated(id(value))
}

fn lock(root: &str, token: &str, creator: Option<&str>) -> DavLock {
    DavLock {
        token: token.to_owned(),
        path: Box::new(path(root)),
        creator: creator.map(id),
        owner: None,
        timeout_at: Some(SystemTime::UNIX_EPOCH),
        timeout: None,
        shared: false,
        deep: true,
    }
}

fn shared(token: &str, creator: Option<&str>) -> DavLock {
    DavLock {
        shared: true,
        ..lock("/locked/", token, creator)
    }
}

fn request(method: DavMethod, target: &str, if_header: Option<&str>) -> DavRequestHead {
    let if_header = if_header.and_then(|value| {
        let mut headers = HeaderMap::new();
        headers.insert("If", HeaderValue::from_str(value).expect("If value"));
        parse_if_header(&headers).expect("If grammar")
    });
    DavRequestHead {
        method,
        target: path(target),
        origin: DavRequestOrigin {
            scheme: "https".to_owned(),
            host: "dav.example".to_owned(),
        },
        depth: None,
        overwrite: None,
        destination: None,
        if_header,
    }
}

fn credentials(
    locks: &Locks,
    request: &DavRequestHead,
    principal: DavPrincipal,
) -> Result<DavMutationCredentials, DavIfEvaluationError> {
    block_on(resolve_mutation_credentials(
        request, principal, &NoFiles, locks, "/webdav",
    ))
}

/// Whether a request to `/locked/member`, with the token in `If`, passes both lock guards.
fn passes(locks: &Locks, method: DavMethod, if_header: Option<&str>, who: DavPrincipal) -> bool {
    let request = request(method, "/locked/member", if_header);
    let credentials = credentials(locks, &request, who).expect("If is true");
    let target = block_on(enforce_unlocked(
        locks,
        &request.target,
        false,
        &credentials,
    ));
    let parent = block_on(enforce_parent_unlocked(
        locks,
        &request.target,
        &credentials,
    ));
    for result in [&target, &parent] {
        if let Err(error) = result {
            assert!(
                matches!(error, DavLockEnforcementError::Conflict { path } if path.as_str() == "/locked/")
            );
        }
    }
    assert_eq!(target.is_ok(), parent.is_ok());
    target.is_ok()
}

#[test]
fn rfc4918_6_4_only_the_creator_can_use_a_submitted_token() {
    let locks = Locks::new(vec![lock("/locked/", TOKEN, Some(ALICE))]);
    let submitted = format!("(<{TOKEN}>)");
    for method in MUTATING_METHODS {
        for (if_header, who, expected) in [
            (Some(submitted.as_str()), principal(ALICE), true),
            (None, principal(ALICE), false),
            (Some(submitted.as_str()), principal(BOB), false),
            (Some(submitted.as_str()), DavPrincipal::Anonymous, false),
        ] {
            assert_eq!(
                passes(&locks, method, if_header, who.clone()),
                expected,
                "{method:?} by {who:?} with {if_header:?}"
            );
        }
    }
}

/// A lock of another protocol, of the product, or without a recorded creator.
#[test]
fn rfc4918_6_4_nobody_can_use_a_lock_no_webdav_principal_created() {
    let locks = Locks::new(vec![lock("/locked/", TOKEN, None)]);
    let submitted = format!("(<{TOKEN}>)");
    for method in MUTATING_METHODS {
        for who in [principal(ALICE), DavPrincipal::Anonymous] {
            assert!(!passes(&locks, method, Some(&submitted), who));
        }
    }
}

#[test]
fn missing_identities_never_match() {
    assert_eq!(DavPrincipalId::new(""), None);
    assert_eq!(id(ALICE).as_str(), ALICE);
}

/// RFC 4918 §7.5.2 gives the first three forms. §10.4.1 does not exempt a tag for another resource
/// or `Not`.
#[test]
fn rfc4918_7_5_2_the_form_of_a_submitted_token_does_not_matter() {
    let locks = Locks::new(vec![lock("/locked/", TOKEN, Some(ALICE))]);
    for if_header in [
        format!("(<{TOKEN}>)"),
        format!("<https://dav.example/webdav/locked/> (<{TOKEN}>)"),
        format!("<https://dav.example/webdav/locked/member> (<{TOKEN}>)"),
        format!("</webdav/elsewhere> (<{TOKEN}>) (Not <DAV:no-lock>)"),
        format!("</webdav/elsewhere> (Not <{TOKEN}>)"),
        format!("(Not <{TOKEN}>) (Not <DAV:no-lock>)"),
    ] {
        assert!(
            passes(&locks, DavMethod::Put, Some(&if_header), principal(ALICE)),
            "{if_header}"
        );
    }
    // Another lock's token is not this lock's token.
    assert!(!passes(
        &locks,
        DavMethod::Put,
        Some("(<urn:uuid:other>) (Not <DAV:no-lock>)"),
        principal(ALICE)
    ));
}

/// RFC 4918 §10.4.3: a submitted token does not help a request whose `If` header is false.
#[test]
fn rfc4918_10_4_3_a_false_if_header_yields_no_credentials() {
    let locks = Locks::new(vec![lock("/locked/", TOKEN, Some(ALICE))]);
    for if_header in [
        format!("(Not <{TOKEN}>)"),
        format!("(<{TOKEN}> [\"other\"])"),
        format!("</webdav/elsewhere> (<{TOKEN}>)"),
    ] {
        let request = request(DavMethod::Put, "/locked/member", Some(&if_header));
        assert!(
            matches!(
                credentials(&locks, &request, principal(ALICE)),
                Err(DavIfEvaluationError::Protocol(error))
                    if error.kind() == DavProtocolErrorKind::PreconditionFailed
            ),
            "{if_header}"
        );
    }
}

/// RFC 4918 §7.4: the member's own token is needed in addition to the collection's.
#[test]
fn rfc4918_7_4_every_lock_root_needs_its_own_token() {
    let locks = Locks::new(vec![
        lock("/locked/", TOKEN, Some(ALICE)),
        lock("/locked/member", "urn:uuid:member", Some(ALICE)),
    ]);
    for (if_header, blocking) in [
        (format!("(<{TOKEN}>)"), Some("/locked/member")),
        ("(<urn:uuid:member>)".to_owned(), Some("/locked/")),
        (format!("(<{TOKEN}> <urn:uuid:member>)"), None),
    ] {
        let request = request(DavMethod::Delete, "/locked/member", Some(&if_header));
        let credentials = credentials(&locks, &request, principal(ALICE)).expect("If is true");
        let result = block_on(enforce_unlocked(
            &locks,
            &request.target,
            true,
            &credentials,
        ));
        match blocking {
            None => assert_eq!(result, Ok(())),
            Some(root) => assert_eq!(
                result,
                Err(DavLockEnforcementError::Conflict { path: path(root) })
            ),
        }
    }
}

/// RFC 4918 §6.2: the holder of one shared lock may use the resource although others share it.
#[test]
fn rfc4918_6_2_only_the_principals_own_shared_lock_counts() {
    let locks = Locks::new(vec![
        shared("urn:uuid:shared-alice", Some(ALICE)),
        shared("urn:uuid:shared-bob", Some(BOB)),
    ]);
    for (token, who, expected) in [
        ("urn:uuid:shared-alice", ALICE, true),
        ("urn:uuid:shared-bob", BOB, true),
        ("urn:uuid:shared-bob", ALICE, false),
    ] {
        let if_header = format!("(<{token}>)");
        assert_eq!(
            passes(&locks, DavMethod::Put, Some(&if_header), principal(who)),
            expected,
            "{who} with {token}"
        );
    }
}

/// RFC 4918 §6.2 is about locks created with LOCK: the principal's own shared lock does not get it
/// past a lock that no `WebDAV` principal created, whatever the scope of that lock.
#[test]
fn a_shared_lock_does_not_clear_a_lock_without_a_creator() {
    for other in [
        shared("urn:uuid:other", None),
        lock("/locked/", "urn:uuid:other", None),
    ] {
        // In either order: the result does not depend on which lock the backend lists first.
        for locks in [
            vec![shared(TOKEN, Some(ALICE)), other.clone()],
            vec![other.clone(), shared(TOKEN, Some(ALICE))],
        ] {
            let locks = Locks::new(locks);
            for if_header in [
                format!("(<{TOKEN}>)"),
                format!("(<{TOKEN}> <urn:uuid:other>)"),
            ] {
                assert!(
                    !passes(&locks, DavMethod::Put, Some(&if_header), principal(ALICE)),
                    "{if_header}"
                );
            }
        }
    }
}

/// The mount root has no parent to check, and a failed lookup is never "unlocked".
#[test]
fn guards_skip_the_mount_root_parent_and_fail_closed() {
    let locks = Locks {
        failing: true,
        ..Locks::default()
    };
    let credentials = DavMutationCredentials::without_tokens(principal(ALICE));
    assert_eq!(
        block_on(enforce_parent_unlocked(
            &locks,
            &DavPath::root(),
            &credentials
        )),
        Ok(())
    );
    for result in [
        block_on(enforce_unlocked(&locks, &path("/a"), false, &credentials)),
        block_on(enforce_parent_unlocked(&locks, &path("/a"), &credentials)),
    ] {
        assert!(matches!(result, Err(DavLockEnforcementError::Backend(_))));
    }
    assert!(matches!(
        block_on(unlock(&locks, &path("/a"), TOKEN, &credentials)),
        Err(DavLockError::Backend)
    ));
}

/// RFC 4918 §6.4 and §9.11.1: the creator or a privileged principal removes a lock, others get 403.
#[test]
fn rfc4918_9_11_1_unlock_needs_the_creator_or_the_privilege() {
    for (creator, who, allowed) in [
        (Some(ALICE), principal(ALICE), true),
        (Some(ALICE), principal(BOB), false),
        (Some(ALICE), principal("admin"), true),
        (Some(ALICE), DavPrincipal::Anonymous, false),
        // The privilege does not reach a lock that no WebDAV principal created.
        (None, principal("admin"), false),
        (None, principal(ALICE), false),
        (None, DavPrincipal::Anonymous, false),
    ] {
        let locks = Locks {
            administrator: Some("admin"),
            ..Locks::new(vec![lock("/locked/", TOKEN, creator)])
        };
        let credentials = DavMutationCredentials::without_tokens(who.clone());
        let result = block_on(unlock(&locks, &path("/locked/member"), TOKEN, &credentials));
        if allowed {
            assert!(result.is_ok(), "{who:?}");
            assert_eq!(locks.removed(), [TOKEN]);
        } else {
            assert!(matches!(result, Err(DavLockError::Forbidden)), "{who:?}");
            assert!(locks.removed().is_empty());
        }
    }
}

/// The unlock privilege allows neither a refresh nor a change of the resource.
#[test]
fn rfc4918_6_4_only_the_creator_refreshes_and_the_privilege_is_for_unlock() {
    let submitted = format!("(<{TOKEN}>)");
    for (creator, who, allowed) in [
        (Some(ALICE), principal(ALICE), true),
        (Some(ALICE), principal(BOB), false),
        (Some(ALICE), principal("admin"), false),
        (Some(ALICE), DavPrincipal::Anonymous, false),
        (None, principal(ALICE), false),
    ] {
        let locks = Locks {
            administrator: Some("admin"),
            ..Locks::new(vec![lock("/locked/", TOKEN, creator)])
        };
        let request = request(DavMethod::Lock, "/locked/member", Some(&submitted));
        let credentials = credentials(&locks, &request, who.clone()).expect("If is true");
        let result = block_on(refresh_lock(
            &locks,
            &request.target,
            TOKEN,
            None,
            &credentials,
        ));
        if allowed {
            assert!(result.is_ok(), "{who:?}");
            assert_eq!(locks.refreshed(), [TOKEN]);
        } else {
            assert!(matches!(result, Err(DavLockError::Forbidden)), "{who:?}");
            assert!(locks.refreshed().is_empty());
        }
        assert_eq!(
            passes(&locks, DavMethod::Put, Some(&submitted), who),
            allowed
        );
    }
}

/// RFC 4918 §9.10.6 and §9.11.1: the request must be within the scope of the lock it names.
#[test]
fn rfc4918_9_11_1_a_lock_that_does_not_cover_the_request_is_a_mismatch() {
    let locks = Locks::new(vec![lock("/locked/", TOKEN, Some(ALICE))]);
    let credentials = DavMutationCredentials::without_tokens(principal(ALICE));
    for (target, token) in [("/elsewhere", TOKEN), ("/locked/", "urn:uuid:unknown")] {
        assert!(matches!(
            block_on(unlock(&locks, &path(target), token, &credentials)),
            Err(DavLockError::TokenMismatch)
        ));
        assert!(matches!(
            block_on(refresh_lock(
                &locks,
                &path(target),
                token,
                None,
                &credentials
            )),
            Err(DavLockError::TokenMismatch)
        ));
    }
    assert!(locks.removed().is_empty() && locks.refreshed().is_empty());
}
