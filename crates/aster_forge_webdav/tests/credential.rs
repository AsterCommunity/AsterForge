//! RFC 4918 §6.4 and §7.5: a request may change what a lock protects only if its `If` header is
//! true, it submitted the lock's token, and its authenticated principal created the lock.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_webdav::ports::backend::DavEntityTag;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use aster_forge_webdav::{
    methods::lock::{
        enforce_parent_unlocked, enforce_unlocked, lock as lock_method, member_locks, unlock,
    },
    methods::resource::resolve_parent,
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavFileSystem, DavLock, DavLockAcquireRequest,
        DavLockAcquireResult, DavLockError, DavLockRefusal, DavLockRemoval, DavLockRenewal,
        DavLockScope, DavLockSystem, DavMetaData, DavRequestResource, DavResolve, DavResolveError,
        DavTarget, DavWriteError,
    },
    ports::credential::{
        DavMutationCredentials, DavPrincipal, DavPrincipalId, resolve_mutation_credentials,
    },
    wire::headers::{DavIfEvaluationError, DavProtocolErrorKind, DavTreeDepth, parse_if_header},
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
};
use futures::executor::block_on;
use http::{HeaderMap, HeaderValue};

const ALICE: &str = "alice";
const BOB: &str = "bob";
const TOKEN: &str = "urn:uuid:alice-lock";
/// No lock was removed or refreshed.
const NONE: [String; 0] = [];
const NOW: SystemTime = SystemTime::UNIX_EPOCH;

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

/// A target that holds only its path: these backends look everything up by path.
struct PathTarget(DavPath);

impl DavTarget for PathTarget {
    fn path(&self) -> &DavPath {
        &self.0
    }
}

fn on(path: &DavPath) -> PathTarget {
    PathTarget(path.clone())
}

/// The parent check of a mutation to `path`, its parent resolved once.
async fn parent_unlocked(
    locks: &Locks,
    path: &DavPath,
    credentials: &DavMutationCredentials,
) -> Result<(), DavWriteError> {
    let parent = resolve_parent(&NoFiles, &on(path))
        .await
        .expect("these backends resolve every parent");
    enforce_parent_unlocked(locks, &parent, credentials).await
}

/// The request's own resource, resolved once from its head.
fn resource(request: &DavRequestHead) -> DavRequestResource<'_, PathTarget> {
    let target = block_on(NoFiles.resolve(request.target())).expect("request target");
    DavRequestResource::bind(request, target).expect("request resource")
}

struct NoFiles;

impl DavResolve for NoFiles {
    type Target = PathTarget;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Ok(on(path)))
    }
}

/// Metadata of nothing: [`NoFiles`] maps no path.
struct NoMeta;

impl DavMetaData for NoMeta {
    fn content_length(&self) -> u64 {
        0
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(NOW)
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<DavEntityTag> {
        None
    }
}

impl DavFileSystem for NoFiles {
    type Metadata = NoMeta;

    fn metadata(
        &self,
        _target: &PathTarget,
    ) -> impl Future<Output = Result<NoMeta, DavBackendError>> + Send {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::NotFound)))
    }

    fn create_dir(
        &self,
        _target: &PathTarget,
        _credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(Err(
            DavBackendError::new(DavBackendErrorKind::Internal).into()
        ))
    }
}

/// Holds locks and records which of them were changed.
#[derive(Default)]
struct Locks {
    held: Vec<DavLock>,
    /// The principal the product lets remove other principals' locks.
    administrator: Option<&'static str>,
    failure: Option<DavBackendErrorKind>,
    queries: Mutex<Vec<(String, DavTreeDepth)>>,
    removed: Mutex<Vec<String>>,
    refreshed: Mutex<Vec<String>>,
}

impl Locks {
    fn new(held: Vec<DavLock>) -> Self {
        Self {
            held,
            ..Self::default()
        }
    }

    /// The locks on an operation's resources: those covering `path` and, at `Infinity`, those below.
    fn touching(
        &self,
        path: &DavPath,
        depth: DavTreeDepth,
    ) -> Result<Vec<DavLock>, DavBackendError> {
        if let Some(kind) = self.failure {
            return Err(DavBackendError::new(kind));
        }
        let whole_tree = DavLock {
            depth: DavTreeDepth::Infinity,
            ..lock(path.as_str(), "", None)
        };
        Ok(self
            .held
            .iter()
            .filter(|lock| {
                lock.covers(path)
                    || (depth == DavTreeDepth::Infinity && whole_tree.covers(&lock.path))
            })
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
    type Target = PathTarget;

    fn now(&self) -> Result<SystemTime, DavBackendError> {
        Ok(NOW)
    }

    fn lock(
        &self,
        _request: DavLockAcquireRequest<'_, PathTarget>,
    ) -> impl Future<Output = Result<DavLockAcquireResult, DavLockError>> + Send {
        std::future::ready(Err(
            DavBackendError::new(DavBackendErrorKind::Internal).into()
        ))
    }

    fn unlock(
        &self,
        removal: DavLockRemoval<'_, PathTarget>,
    ) -> impl Future<Output = Result<(), DavLockError>> + Send {
        std::future::ready({
            self.removed
                .lock()
                .unwrap()
                .push(removal.token().to_owned());
            Ok(())
        })
    }

    fn refresh(
        &self,
        renewal: DavLockRenewal<'_, PathTarget>,
    ) -> impl Future<Output = Result<DavLock, DavLockError>> + Send {
        std::future::ready({
            self.refreshed
                .lock()
                .unwrap()
                .push(renewal.token().to_owned());
            self.held
                .iter()
                .find(|lock| lock.token == renewal.token() && lock.covers(renewal.target().path()))
                .cloned()
                .ok_or(DavLockError::TokenMismatch)
        })
    }

    fn may_remove_lock(
        &self,
        principal: &DavPrincipalId,
        _lock: &DavLock,
    ) -> impl Future<Output = Result<bool, DavBackendError>> + Send {
        std::future::ready(Ok(self.administrator == Some(principal.as_str())))
    }

    fn discover(
        &self,
        target: &PathTarget,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(self.touching(target.path(), DavTreeDepth::Zero))
    }

    fn discover_members(
        &self,
        collection: &PathTarget,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready({
            let collection = collection.path();
            self.queries
                .lock()
                .unwrap()
                .push((collection.as_str().to_owned(), DavTreeDepth::Infinity));
            self.touching(collection, DavTreeDepth::Infinity)
        })
    }

    fn conflicting_locks(
        &self,
        target: &PathTarget,
        depth: DavTreeDepth,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready({
            let path = target.path();
            self.queries
                .lock()
                .unwrap()
                .push((path.as_str().to_owned(), depth));
            self.touching(path, depth)
        })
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
        path: path(root),
        creator: creator.map(id),
        owner: None,
        timeout_at: Some(NOW + Duration::from_secs(1)),
        scope: DavLockScope::Exclusive,
        depth: DavTreeDepth::Infinity,
    }
}

fn shared(token: &str, creator: Option<&str>) -> DavLock {
    DavLock {
        scope: DavLockScope::Shared,
        ..lock("/locked/", token, creator)
    }
}

fn request(method: DavMethod, target: &str, if_header: Option<&str>) -> DavRequestHead {
    let if_header = if_header.and_then(|value| {
        let mut headers = HeaderMap::new();
        headers.insert("If", HeaderValue::from_str(value).expect("If value"));
        parse_if_header(&headers).expect("If grammar")
    });
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("/webdav{target}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");
    let mut head = DavRequestHead::parse_known_method(
        DavMethod::Get,
        &target,
        &HeaderMap::new(),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    head.method = method;
    head.if_header = if_header;
    head
}

/// A LOCK or UNLOCK request to `target` with `headers`, run through Forge: its status.
fn lock_status(
    locks: &Locks,
    method: DavMethod,
    target: &str,
    headers: &[(&str, &str)],
    who: DavPrincipal,
) -> http::StatusCode {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("/webdav{target}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            http::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    let head = DavRequestHead::parse_known_method(
        method,
        &target,
        &map,
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    let resource = resource(&head);
    let response = block_on(async {
        match method {
            DavMethod::Unlock => unlock(&NoFiles, locks, &resource, who, "/webdav").await,
            _ => {
                lock_method(
                    &NoFiles,
                    locks,
                    &resource,
                    who,
                    b"",
                    Duration::from_mins(1),
                    "/webdav",
                )
                .await
            }
        }
    });
    response.status
}

fn credentials(
    locks: &Locks,
    request: &DavRequestHead,
    principal: DavPrincipal,
) -> Result<DavMutationCredentials, DavIfEvaluationError> {
    block_on(resolve_mutation_credentials(
        principal,
        &NoFiles,
        locks,
        &resource(request),
        "/webdav",
    ))
}

/// Whether a request to `/locked/member`, with the token in `If`, passes both lock guards.
fn passes(locks: &Locks, method: DavMethod, if_header: Option<&str>, who: DavPrincipal) -> bool {
    let request = request(method, "/locked/member", if_header);
    let credentials = credentials(locks, &request, who).expect("If is true");
    let target = block_on(enforce_unlocked(
        locks,
        &on(request.target()),
        DavTreeDepth::Zero,
        &credentials,
    ));
    let parent = block_on(parent_unlocked(locks, request.target(), &credentials));
    for result in [&target, &parent] {
        if let Err(error) = result {
            assert!(
                matches!(error, DavWriteError::Locked(refusal) if refusal.lock_root().as_str() == "/locked/")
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

/// RFC 4918 §7.4: a depth-0 collection lock protects the collection's membership, not its members'
/// content. A member's own lock is needed in addition to change the member.
#[test]
fn rfc4918_7_4_membership_and_member_content_need_their_own_locks() {
    let collection = DavLock {
        depth: DavTreeDepth::Zero,
        ..lock("/locked/", TOKEN, Some(ALICE))
    };
    let member = DavLock {
        depth: DavTreeDepth::Zero,
        ..lock("/locked/member", "urn:uuid:member", Some(ALICE))
    };
    let locks = Locks::new(vec![collection, member]);
    for (if_header, content, membership) in [
        ("(Not <DAV:no-lock>)".to_owned(), false, false),
        (format!("(<{TOKEN}>) (Not <DAV:no-lock>)"), false, true),
        ("(<urn:uuid:member>)".to_owned(), true, false),
        (format!("(<{TOKEN}>) (<urn:uuid:member>)"), true, true),
    ] {
        let request = request(DavMethod::Delete, "/locked/member", Some(&if_header));
        let credentials = credentials(&locks, &request, principal(ALICE)).expect("If is true");
        let target = request.target();
        assert_eq!(
            block_on(enforce_unlocked(
                &locks,
                &on(target),
                DavTreeDepth::Zero,
                &credentials
            ))
            .is_ok(),
            content,
            "{if_header}"
        );
        assert_eq!(
            block_on(parent_unlocked(&locks, target, &credentials)).is_ok(),
            membership,
            "{if_header}"
        );
    }
}

/// The guards ask for the scope they were given, and the parent guard for the parent alone.
#[test]
fn guards_pass_the_operation_scope_to_the_backend() {
    let locks = Locks::default();
    let credentials = DavMutationCredentials::without_tokens(principal(ALICE));
    for depth in [DavTreeDepth::Zero, DavTreeDepth::Infinity] {
        assert_eq!(
            block_on(enforce_unlocked(
                &locks,
                &on(&path("/a/b/")),
                depth,
                &credentials
            )),
            Ok(())
        );
    }
    assert_eq!(
        block_on(parent_unlocked(&locks, &path("/a/b/"), &credentials)),
        Ok(())
    );
    assert_eq!(
        *locks.queries.lock().unwrap(),
        [
            ("/a/b/".to_owned(), DavTreeDepth::Zero),
            ("/a/b/".to_owned(), DavTreeDepth::Infinity),
            ("/a/".to_owned(), DavTreeDepth::Zero),
        ]
    );
}

/// An `Infinity` operation meets the locks below its target; a `Zero` one does not.
#[test]
fn deep_operations_need_the_locks_of_members() {
    let locks = Locks::new(vec![lock("/tree/member", TOKEN, Some(BOB))]);
    let credentials = DavMutationCredentials::without_tokens(principal(ALICE));
    let check = |depth| {
        block_on(enforce_unlocked(
            &locks,
            &on(&path("/tree/")),
            depth,
            &credentials,
        ))
    };
    assert_eq!(check(DavTreeDepth::Zero), Ok(()));
    assert_eq!(
        check(DavTreeDepth::Infinity),
        Err(DavWriteError::Locked(DavLockRefusal::TokenNotSubmitted {
            lock_root: path("/tree/member"),
            checked: Some(path("/tree/")),
        }))
    );
}

/// A refusal says whether the client already sent the token, and its `Display` never quotes the
/// client-influenced lock root (R1).
#[test]
fn a_refusal_display_is_fixed_text() {
    let root = path("/users/alice/private");
    let checked = path("/users/alice/private/item");
    assert_eq!(
        DavLockRefusal::TokenNotSubmitted {
            lock_root: root.clone(),
            checked: Some(checked.clone()),
        }
        .to_string(),
        "the lock token was not submitted"
    );
    assert_eq!(
        DavLockRefusal::NotUsable {
            lock_root: root,
            checked: Some(checked),
        }
        .to_string(),
        "the lock cannot be used by this principal"
    );
}

/// A refusal says whether the client already sent the token.
#[test]
fn a_refusal_tells_a_missing_token_from_an_unusable_lock() {
    let locks = Locks::new(vec![lock("/locked/", TOKEN, Some(ALICE))]);
    let submitted = format!("(<{TOKEN}>)");
    let refusals = [
        DavLockRefusal::TokenNotSubmitted {
            lock_root: path("/locked/"),
            checked: Some(path("/locked/member")),
        },
        DavLockRefusal::NotUsable {
            lock_root: path("/locked/"),
            checked: Some(path("/locked/member")),
        },
    ];
    for (if_header, refusal) in [None, Some(submitted.as_str())].into_iter().zip(refusals) {
        let request = request(DavMethod::Put, "/locked/member", if_header);
        let credentials = credentials(&locks, &request, principal(BOB)).expect("If is true");
        assert_eq!(
            block_on(enforce_unlocked(
                &locks,
                &on(request.target()),
                DavTreeDepth::Zero,
                &credentials
            )),
            Err(DavWriteError::Locked(refusal))
        );
    }
}

/// RFC 4918 §6.6: an expired lock neither blocks nor helps, whichever backend still lists it.
#[test]
fn rfc4918_6_6_expired_locks_do_not_count() {
    let expired = |lock: DavLock| DavLock {
        timeout_at: Some(NOW),
        ..lock
    };
    let submitted = format!("(<{TOKEN}>) (Not <DAV:no-lock>)");
    let who = || principal(ALICE);

    let blocking = Locks::new(vec![expired(lock("/locked/", "urn:uuid:bob", Some(BOB)))]);
    assert!(passes(&blocking, DavMethod::Put, None, who()));

    let helping = Locks::new(vec![
        expired(shared(TOKEN, Some(ALICE))),
        shared("urn:uuid:bob", Some(BOB)),
    ]);
    assert!(!passes(&helping, DavMethod::Put, Some(&submitted), who()));

    let own = Locks::new(vec![expired(lock("/locked/", TOKEN, Some(ALICE)))]);
    let request = request(DavMethod::Lock, "/locked/", Some(&submitted));
    // §9.10.6: a refresh of a lock that is gone is 412; §9.11.1: an UNLOCK of one is 409.
    assert_eq!(
        lock_status(
            &own,
            DavMethod::Lock,
            "/locked/",
            &[("If", &submitted)],
            who()
        ),
        http::StatusCode::PRECONDITION_FAILED
    );
    let token = format!("<{TOKEN}>");
    assert_eq!(
        lock_status(
            &own,
            DavMethod::Unlock,
            "/locked/",
            &[("Lock-Token", &token)],
            who()
        ),
        http::StatusCode::CONFLICT
    );
    assert_eq!(own.removed(), NONE);
    assert_eq!(own.refreshed(), NONE);
    assert!(
        block_on(member_locks(&own, &on(request.target())))
            .expect("member locks")
            .is_empty()
    );

    // In `If`, the token of an expired lock matches nothing.
    let stale = format!("(<{TOKEN}>)");
    let stale = self::request(DavMethod::Put, "/locked/", Some(&stale));
    assert!(self::credentials(&own, &stale, who()).is_err());
}

/// One query serves every member of a listing.
#[test]
fn member_locks_serve_a_whole_listing() {
    let locks = Locks::new(vec![
        lock("/", "urn:uuid:root", Some(ALICE)),
        lock("/list/a", "urn:uuid:a", Some(BOB)),
        lock("/elsewhere", "urn:uuid:elsewhere", Some(BOB)),
    ]);
    let found = block_on(member_locks(&locks, &on(&path("/list/")))).expect("member locks");
    let tokens = |member: &str| {
        found
            .iter()
            .filter(|lock| lock.covers(&path(member)))
            .map(|lock| lock.token.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(tokens("/list/a"), ["urn:uuid:root", "urn:uuid:a"]);
    assert_eq!(tokens("/list/b/"), ["urn:uuid:root"]);
    assert_eq!(locks.queries.lock().unwrap().len(), 1);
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
        failure: Some(DavBackendErrorKind::Internal),
        ..Locks::default()
    };
    let credentials = DavMutationCredentials::without_tokens(principal(ALICE));
    assert_eq!(
        block_on(parent_unlocked(&locks, &DavPath::root(), &credentials)),
        Ok(())
    );
    for result in [
        block_on(enforce_unlocked(
            &locks,
            &on(&path("/a")),
            DavTreeDepth::Zero,
            &credentials,
        )),
        block_on(parent_unlocked(&locks, &path("/a"), &credentials)),
    ] {
        assert!(matches!(result, Err(DavWriteError::Backend(_))));
    }
    // A backend's refusal stays a 403; everything else is a failure.
    let token = format!("<{TOKEN}>");
    for (kind, status) in [
        (
            DavBackendErrorKind::Internal,
            http::StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (DavBackendErrorKind::Forbidden, http::StatusCode::FORBIDDEN),
    ] {
        let locks = Locks {
            failure: Some(kind),
            ..Locks::default()
        };
        assert_eq!(
            lock_status(
                &locks,
                DavMethod::Unlock,
                "/a",
                &[("Lock-Token", &token)],
                principal(ALICE)
            ),
            status
        );
    }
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
        let token = format!("<{TOKEN}>");
        let status = lock_status(
            &locks,
            DavMethod::Unlock,
            "/locked/member",
            &[("Lock-Token", &token)],
            who.clone(),
        );
        if allowed {
            assert_eq!(status, http::StatusCode::NO_CONTENT, "{who:?}");
            assert_eq!(locks.removed(), [TOKEN]);
        } else {
            assert_eq!(status, http::StatusCode::FORBIDDEN, "{who:?}");
            assert_eq!(locks.removed(), NONE);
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
        let status = lock_status(
            &locks,
            DavMethod::Lock,
            "/locked/member",
            &[("If", &submitted)],
            who.clone(),
        );
        if allowed {
            assert_eq!(status, http::StatusCode::OK, "{who:?}");
            assert_eq!(locks.refreshed(), [TOKEN]);
        } else {
            assert_eq!(status, http::StatusCode::FORBIDDEN, "{who:?}");
            assert_eq!(locks.refreshed(), NONE);
        }
        assert_eq!(
            passes(&locks, DavMethod::Put, Some(&submitted), who),
            allowed
        );
    }
}

/// RFC 4918 §9.10.6 and §9.11.1: the request must be within the scope of the lock it names. A
/// refresh that names a lock elsewhere is 412, and one whose token names no lock fails its `If`
/// header, 412 too; an UNLOCK of either is 409.
#[test]
fn rfc4918_9_11_1_a_lock_that_does_not_cover_the_request_is_a_mismatch() {
    let locks = Locks::new(vec![lock("/locked/", TOKEN, Some(ALICE))]);
    for (target, token, tag) in [
        ("/elsewhere", TOKEN, "</webdav/locked/> "),
        ("/locked/", "urn:uuid:unknown", ""),
    ] {
        let lock_token = format!("<{token}>");
        assert_eq!(
            lock_status(
                &locks,
                DavMethod::Unlock,
                target,
                &[("Lock-Token", &lock_token)],
                principal(ALICE)
            ),
            http::StatusCode::CONFLICT,
            "{target}"
        );
        let if_header = format!("{tag}(<{token}>)");
        assert_eq!(
            lock_status(
                &locks,
                DavMethod::Lock,
                target,
                &[("If", &if_header)],
                principal(ALICE)
            ),
            http::StatusCode::PRECONDITION_FAILED,
            "{target}"
        );
    }
    assert_eq!(locks.removed(), NONE);
    assert_eq!(locks.refreshed(), NONE);
}

#[path = "credential/commit.rs"]
mod commit;
#[path = "credential/decision.rs"]
mod decision;
#[path = "credential/oracle.rs"]
mod oracle;
