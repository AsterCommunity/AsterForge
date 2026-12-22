//! Contract tests for `If` header state evaluation and the parent-collection guard.

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::ports::backend::DavEntityTag;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use aster_forge_webdav::{
    methods::conditional::{
        DavConditionalEvaluationError, DavConditionalOutcome, DavConditionalPlan,
        DavConditionalResource, plan_conditionals_with_backends,
    },
    methods::resource::{DavParentCollectionError, enforce_parent_collection, resolve_parent},
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavFileSystem, DavLock, DavLockAcquireRequest,
        DavLockAcquireResult, DavLockError, DavLockRemoval, DavLockRenewal, DavLockScope,
        DavLockSystem, DavMetaData, DavRequestResource, DavResolve, DavResolveError, DavTarget,
        DavWriteError,
    },
    ports::credential::{DavMutationCredentials, DavPrincipalId},
    wire::headers::{
        DavIfEvaluationError, DavTreeDepth, IfHeader, enforce_if_header_with_backends,
        parse_if_header,
    },
    wire::request::{DavMethod, DavRequestHead, DavRequestOrigin},
};
use http::header::{HeaderMap, HeaderValue};

/// A target that holds only its path: these backends look everything up by path.
struct PathTarget(DavPath);

impl DavTarget for PathTarget {
    fn path(&self) -> &DavPath {
        &self.0
    }
}

fn target(path: &str) -> PathTarget {
    PathTarget(DavPath::new(path).expect("test target path"))
}

/// A `method` request to `path` whose `If` header is `if_header`, parsed as a transport does.
fn head(method: DavMethod, path: &str, if_header: Option<&IfHeader>) -> DavRequestHead {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("/webdav{path}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).expect("request target");
    let mut head = DavRequestHead::parse_known_method(
        DavMethod::Get,
        &target,
        &HeaderMap::new(),
        aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
    )
    .expect("request head");
    head.method = method;
    head.if_header = if_header.cloned();
    head
}

/// Plans the conditionals of a `method` request to `path` through the backends.
fn plan_request(
    filesystem: &TestFileSystem,
    locks: &TestLockSystem,
    path: &str,
    if_header: Option<&IfHeader>,
    method: DavMethod,
    headers: &HeaderMap,
    resource: DavConditionalResource<'_>,
) -> Result<DavConditionalPlan, DavConditionalEvaluationError> {
    let head = head(method, path, if_header);
    futures::executor::block_on(async {
        let target = filesystem
            .resolve(head.target())
            .await
            .expect("these backends resolve every path");
        let request = DavRequestResource::bind(&head, target).expect("the request's own path");
        plan_conditionals_with_backends(filesystem, locks, &request, "/webdav", headers, resource)
            .await
    })
}

/// Evaluates `if_header` as the `If` header of a PUT to `path` through the backends.
async fn enforce(
    filesystem: &TestFileSystem,
    locks: &TestLockSystem,
    path: &str,
    if_header: Option<&IfHeader>,
) -> Result<(), DavIfEvaluationError> {
    let head = head(DavMethod::Put, path, if_header);
    let target = filesystem
        .resolve(head.target())
        .await
        .expect("these backends resolve every path");
    let request = DavRequestResource::bind(&head, target).expect("the request's own path");
    enforce_if_header_with_backends(filesystem, locks, &request, "/webdav").await
}

#[derive(Clone)]
struct TestMeta {
    etag: Option<String>,
    is_dir: bool,
}

impl DavMetaData for TestMeta {
    fn content_length(&self) -> u64 {
        0
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH)
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn etag(&self) -> Option<DavEntityTag> {
        self.etag
            .clone()
            .map(|etag| DavEntityTag::new(etag).expect("entity tag"))
    }
}

#[derive(Default)]
struct TestFileSystem {
    etags: HashMap<String, String>,
    directories: HashSet<String>,
    failures: HashMap<String, DavBackendErrorKind>,
}

impl DavResolve for TestFileSystem {
    type Target = PathTarget;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Ok(PathTarget(path.clone())))
    }
}

impl DavFileSystem for TestFileSystem {
    type Metadata = TestMeta;

    fn metadata(
        &self,
        target: &PathTarget,
    ) -> impl Future<Output = Result<TestMeta, DavBackendError>> + Send {
        std::future::ready('port: {
            let path = target.path();
            if let Some(kind) = self.failures.get(path.as_str()) {
                break 'port Err(DavBackendError::new(*kind));
            }
            let is_dir = self.directories.contains(path.as_str());
            let etag = self.etags.get(path.as_str()).cloned();
            let exists = etag.is_some();
            if !is_dir && !exists {
                break 'port Err(DavBackendError::new(DavBackendErrorKind::NotFound));
            }
            Ok(TestMeta { etag, is_dir })
        })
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

#[derive(Default)]
struct TestLockSystem {
    discovered: Vec<DavLock>,
    discovery_failure: Option<DavBackendErrorKind>,
}

impl DavLockSystem for TestLockSystem {
    type Target = PathTarget;

    fn now(&self) -> Result<SystemTime, DavBackendError> {
        Ok(SystemTime::UNIX_EPOCH)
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
        _removal: DavLockRemoval<'_, PathTarget>,
    ) -> impl Future<Output = Result<(), DavLockError>> + Send {
        std::future::ready(Err(DavLockError::TokenMismatch))
    }

    fn refresh(
        &self,
        _renewal: DavLockRenewal<'_, PathTarget>,
    ) -> impl Future<Output = Result<DavLock, DavLockError>> + Send {
        std::future::ready(Err(DavLockError::TokenMismatch))
    }

    fn discover(
        &self,
        target: &PathTarget,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready('port: {
            let path = target.path();
            if let Some(kind) = self.discovery_failure {
                break 'port Err(DavBackendError::new(kind));
            }
            Ok(self
                .discovered
                .iter()
                .filter(|lock| lock.path.as_str() == path.as_str())
                .cloned()
                .collect())
        })
    }

    fn discover_members(
        &self,
        _collection: &PathTarget,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Unsupported)))
    }

    fn conflicting_locks(
        &self,
        _target: &PathTarget,
        _depth: DavTreeDepth,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::Unsupported)))
    }
}

fn lock(path: &str, token: &str) -> DavLock {
    DavLock {
        token: token.to_owned(),
        path: DavPath::new(path).expect("test lock path should be valid"),
        creator: None,
        owner: None,
        timeout_at: None,
        scope: DavLockScope::Exclusive,
        depth: DavTreeDepth::Infinity,
    }
}

#[test]
fn backend_conditional_entrypoint_covers_success_backend_and_representation_failures() {
    let path = "/file.txt";
    let mut if_headers = HeaderMap::new();
    if_headers.insert("If", HeaderValue::from_static("([\"v1\"])"));
    let if_header = parse_if_header(&if_headers)
        .expect("If grammar")
        .expect("If header");
    let mut filesystem = TestFileSystem::default();
    filesystem.etags.insert(path.to_owned(), "v1".to_owned());
    let locks = TestLockSystem::default();
    let v1 = DavEntityTag::new("v1").expect("entity tag");
    let resource = DavConditionalResource {
        existence: Existence::Exists,
        etag: Some(&v1),
        last_modified: Some(SystemTime::UNIX_EPOCH),
    };

    let plan = plan_request(
        &filesystem,
        &locks,
        path,
        Some(&if_header),
        DavMethod::Put,
        &HeaderMap::new(),
        resource,
    )
    .expect("backend conditional plan");
    assert_eq!(plan.outcome, DavConditionalOutcome::Proceed);

    filesystem
        .failures
        .insert(path.to_owned(), DavBackendErrorKind::Internal);
    let error = plan_request(
        &filesystem,
        &locks,
        path,
        Some(&if_header),
        DavMethod::Put,
        &HeaderMap::new(),
        resource,
    )
    .expect_err("filesystem error should cross the backend boundary");
    assert!(matches!(
        error,
        DavConditionalEvaluationError::Backend(error)
            if error.kind == DavBackendErrorKind::Internal
    ));

    let plan = plan_request(
        &filesystem,
        &locks,
        path,
        None,
        DavMethod::Get,
        &HeaderMap::new(),
        DavConditionalResource {
            existence: Existence::Exists,
            etag: None,
            last_modified: Some(SystemTime::UNIX_EPOCH - Duration::from_secs(1)),
        },
    )
    .expect("unconditional planning should skip unrepresentable metadata");
    let mut response_headers = HeaderMap::new();
    plan.apply_response_headers(http::StatusCode::OK, &mut response_headers);
    assert!(response_headers.is_empty());

    let mut conditional_headers = HeaderMap::new();
    conditional_headers.insert(
        "If-Modified-Since",
        HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"),
    );
    let error = plan_request(
        &filesystem,
        &locks,
        path,
        None,
        DavMethod::Get,
        &conditional_headers,
        DavConditionalResource {
            existence: Existence::Exists,
            etag: None,
            last_modified: Some(SystemTime::UNIX_EPOCH - Duration::from_secs(1)),
        },
    )
    .expect_err("an active date condition requires representable metadata");
    assert!(matches!(
        error,
        DavConditionalEvaluationError::InvalidRepresentation
    ));
}

/// RFC 4918 §6.4 makes the UNLOCK privilege optional; a backend that says nothing grants none.
#[test]
fn nobody_may_remove_another_principals_lock_by_default() {
    let locks = TestLockSystem::default();
    let administrator = DavPrincipalId::new("administrator").expect("principal id");
    let lock = lock("/a.txt", "urn:uuid:lock");
    assert_eq!(
        futures::executor::block_on(locks.may_remove_lock(&administrator, &lock)),
        Ok(false)
    );
}

fn if_header(value: &'static str) -> aster_forge_webdav::wire::headers::IfHeader {
    let mut headers = HeaderMap::new();
    headers.insert("If", HeaderValue::from_static(value));
    parse_if_header(&headers)
        .expect("test If header should parse")
        .expect("test If header should exist")
}

#[test]
fn backend_if_resolver_combines_filesystem_etag_and_lock_tokens() {
    let path = "/a.txt";
    futures::executor::block_on(async {
        let filesystem = TestFileSystem {
            etags: HashMap::from([("/a.txt".to_owned(), "etag-a".to_owned())]),
            ..TestFileSystem::default()
        };
        let lock_system = TestLockSystem {
            discovered: vec![lock("/a.txt", "urn:uuid:lock-a")],
            ..TestLockSystem::default()
        };
        let header = if_header("(<urn:uuid:lock-a> [\"etag-a\"])");

        enforce(&filesystem, &lock_system, path, Some(&header))
            .await
            .expect("matching filesystem and lock state should satisfy If");
    });
}

#[test]
fn backend_if_resolver_preserves_failures_and_treats_missing_as_empty_state() {
    let path = "/a.txt";
    futures::executor::block_on(async {
        let failing = TestFileSystem {
            failures: HashMap::from([("/a.txt".to_owned(), DavBackendErrorKind::Forbidden)]),
            ..TestFileSystem::default()
        };
        let error = enforce(
            &failing,
            &TestLockSystem::default(),
            path,
            Some(&if_header("(Not [\"etag-a\"])")),
        )
        .await
        .expect_err("filesystem failure should remain a backend failure");
        assert!(matches!(
            error,
            DavIfEvaluationError::Backend(error) if error.kind == DavBackendErrorKind::Forbidden
        ));

        enforce(
            &TestFileSystem::default(),
            &TestLockSystem::default(),
            path,
            Some(&if_header("(Not [\"etag-a\"])")),
        )
        .await
        .expect("a missing resource should contribute empty state");

        let locks = TestLockSystem {
            discovery_failure: Some(DavBackendErrorKind::Internal),
            ..TestLockSystem::default()
        };
        let error = enforce(
            &TestFileSystem::default(),
            &locks,
            path,
            Some(&if_header("(Not <urn:uuid:missing>)")),
        )
        .await
        .expect_err("lock discovery failure should remain a backend failure");
        assert!(matches!(
            error,
            DavIfEvaluationError::Backend(error) if error.kind == DavBackendErrorKind::Internal
        ));
    });
}

/// Resolves the parent of `path` once and checks it as a collection, as a mutation does.
async fn parent_collection(
    filesystem: &TestFileSystem,
    path: &str,
) -> Result<(), DavParentCollectionError> {
    let parent = resolve_parent(filesystem, &target(path))
        .await
        .expect("test parent resolution");
    enforce_parent_collection(filesystem, &parent).await
}

#[test]
fn parent_collection_guard_covers_root_collection_missing_and_backend_boundaries() {
    futures::executor::block_on(async {
        let filesystem = TestFileSystem {
            directories: HashSet::from(["/folder/".to_owned()]),
            etags: HashMap::from([("/file/".to_owned(), "etag-file".to_owned())]),
            failures: HashMap::from([("/private/".to_owned(), DavBackendErrorKind::Forbidden)]),
        };

        let root_error = parent_collection(&filesystem, "/")
            .await
            .expect_err("the mount root cannot be created below itself");
        assert!(matches!(
            root_error,
            DavParentCollectionError::MethodNotAllowed
        ));

        assert!(
            parent_collection(&filesystem, "/new.txt").await.is_ok(),
            "the implicit mount root is a valid parent"
        );
        assert!(
            parent_collection(&filesystem, "/folder/new.txt")
                .await
                .is_ok(),
            "an existing collection is a valid parent"
        );
        let literal_filesystem = TestFileSystem {
            directories: HashSet::from(["/folder%2F/".to_owned()]),
            ..TestFileSystem::default()
        };
        assert!(
            parent_collection(&literal_filesystem, "/folder%252F/new.txt")
                .await
                .is_ok(),
            "canonical literal percent parents must not be parsed as encoded request input"
        );

        for path in ["/file/new.txt", "/missing/new.txt"] {
            let response = parent_collection(&filesystem, path)
                .await
                .expect_err("a file or missing resource cannot be a collection parent");
            assert!(matches!(response, DavParentCollectionError::Conflict));
        }

        let response = parent_collection(&filesystem, "/private/new.txt")
            .await
            .expect_err("backend errors must retain their protocol classification");
        assert!(matches!(
            response,
            DavParentCollectionError::Backend(error)
                if error.kind == aster_forge_webdav::ports::backend::DavBackendErrorKind::Forbidden
        ));
    });
}
