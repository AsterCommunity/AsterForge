//! The PUT planner: content handling, preconditions, and capability snapshots.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::future::Future;
use std::time::SystemTime;

use bytes::Bytes;

use aster_forge_utils::http_validators::Existence;

use crate::{
    discovery::capability::{
        DavCapabilityDeclaration, DavCapabilityProvider, DavCapabilitySnapshot, DavClass1Profile,
        DavClass1Support, DavPartialPutCapability, DavPartialPutSupport,
        DavPrivateUpdateRangeCapability, DavPrivateUpdateRangeSupport, DavResourceState,
        DavVersionControlExtension, DavVersionControlSupport, DavVersioningCapabilities,
        DavVersioningState, DavWithExtension, DavWithPartialPut, DavWithPrivateUpdateRange,
        DavWriteCapabilities, DavWritePrecondition, plan_capabilities,
    },
    discovery::extension::{DavExtensionPackage, DavExtensionSet},
    methods::put::{
        DavPutPlanError, DavPutResourceState, DavPutWritePlan, WriteCondition, WriteTarget,
        plan_put_request, put_plan_error_response, put_success_response, write_condition,
    },
    path::DavPath,
    ports::backend::{
        DavBackendError, DavEntityTag, DavFileSystem, DavMetaData, DavRandomWriteHandle,
        DavResolve, DavResolveError, DavTarget, DavWriteError, DavWriteHandle, DavWriteMode,
        DavWriteOptions, DavWriteSystem,
    },
    ports::credential::DavMutationCredentials,
    wire::headers::DavProtocolErrorKind,
    wire::request::{DavMethod, DavMethodSet},
};
use http::header::{
    CONTENT_LENGTH, CONTENT_LOCATION, CONTENT_RANGE, ETAG, IF_MATCH, IF_NONE_MATCH,
    IF_UNMODIFIED_SINCE,
};
use http::{HeaderMap, HeaderValue, StatusCode};

/// The provider these planner tests plan through: class 1, version control and both partial
/// updates, whose range write is [`NoBackend`]'s.
struct Planner;

impl DavClass1Support for Planner {}
impl DavVersionControlSupport for Planner {}

impl DavPartialPutSupport for Planner {
    type Writes = NoBackend;
}

impl DavPrivateUpdateRangeSupport for Planner {
    type Writes = NoBackend;
}

impl DavCapabilityProvider for Planner {
    type Profile = DavWithPrivateUpdateRange<
        DavWithPartialPut<DavWithExtension<DavClass1Profile, DavVersionControlExtension>>,
    >;
}

/// A write port with a range write that the planner tests never reach: planning only reads its
/// `RangeHandle` type.
enum NoBackend {}

impl DavTarget for NoBackend {
    fn path(&self) -> &DavPath {
        match *self {}
    }
}

impl DavMetaData for NoBackend {
    fn content_length(&self) -> u64 {
        match *self {}
    }

    fn modified(&self) -> Option<SystemTime> {
        match *self {}
    }

    fn is_dir(&self) -> bool {
        match *self {}
    }

    fn etag(&self) -> Option<DavEntityTag> {
        match *self {}
    }
}

#[expect(
    unreachable_code,
    reason = "an uninhabited type: the future wraps a value that cannot exist"
)]
impl DavResolve for NoBackend {
    type Target = Self;

    fn resolve<'a>(
        &'a self,
        _path: &'a DavPath,
    ) -> impl Future<Output = Result<Self, DavResolveError>> + Send + 'a {
        std::future::ready(match *self {})
    }
}

#[expect(
    unreachable_code,
    reason = "an uninhabited type: the future wraps a value that cannot exist"
)]
impl DavFileSystem for NoBackend {
    type Metadata = Self;

    fn metadata<'a>(
        &'a self,
        _target: &'a Self,
    ) -> impl Future<Output = Result<Self, DavBackendError>> + Send + 'a {
        std::future::ready(match *self {})
    }

    fn create_dir<'a>(
        &'a self,
        _target: &'a Self,
        _credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send + 'a {
        std::future::ready(match *self {})
    }
}

#[expect(
    unreachable_code,
    reason = "an uninhabited type: the future wraps a value that cannot exist"
)]
impl DavWriteHandle for NoBackend {
    fn write_bytes(
        &mut self,
        _buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        std::future::ready(match *self {})
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(match self {})
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        std::future::ready(match self {})
    }
}

#[expect(
    unreachable_code,
    reason = "an uninhabited type: the future wraps a value that cannot exist"
)]
impl DavRandomWriteHandle for NoBackend {
    fn current_length(&self) -> u64 {
        match *self {}
    }

    fn write_at(
        &mut self,
        _offset: u64,
        _buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        std::future::ready(match *self {})
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(match self {})
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        std::future::ready(match self {})
    }
}

#[expect(
    unreachable_code,
    reason = "an uninhabited type: the future wraps a value that cannot exist"
)]
impl DavWriteSystem for NoBackend {
    type Handle = Self;
    type RangeHandle = Self;
    type Version = Self;

    fn version<'a>(&'a self, metadata: &'a Self) -> Option<&'a Self> {
        Some(metadata)
    }

    fn open_write<'a>(
        &'a self,
        _target: &'a Self,
        _mode: DavWriteMode<'a, Self>,
        _options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self, DavWriteError>> + Send + 'a {
        std::future::ready(match *self {})
    }
}

fn put_snapshot(writes: DavWriteCapabilities) -> DavCapabilitySnapshot {
    let mut declaration = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Put]),
    );
    declaration.writes = writes;
    plan_capabilities::<Planner>(declaration).expect("valid PUT capability snapshot")
}

#[test]
fn put_planner_applies_core_versioning_preconditions_before_storage_write() {
    let mut declaration = DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options, DavMethod::Put]),
    );
    declaration.versioning = DavVersioningCapabilities {
        state: DavVersioningState::Version,
        ..DavVersioningCapabilities::default()
    };
    declaration.compliance.class1 = true;
    declaration.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::VersionControl]);
    let snapshot = plan_capabilities::<Planner>(declaration).expect("immutable version snapshot");
    let error = plan_put_request(&snapshot, &HeaderMap::new(), existing(Some("v1")))
        .expect_err("immutable version PUT must be rejected");
    assert!(matches!(
        error,
        DavPutPlanError::Versioning(
            crate::methods::deltav::DavVersioningPrecondition::CannotModifyVersion
        )
    ));
    let response = put_plan_error_response(&snapshot, &error);
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(
        String::from_utf8(match response.body {
            crate::wire::response::DavResponseBody::Bytes(body) => body.to_vec(),
            _ => Vec::new(),
        })
        .expect("UTF-8 DAV error")
        .contains("cannot-modify-version")
    );
}

fn ordinary_put_snapshot() -> DavCapabilitySnapshot {
    put_snapshot(DavWriteCapabilities::default())
}

fn partial_put_snapshot(precondition: DavWritePrecondition) -> DavCapabilitySnapshot {
    put_snapshot(DavWriteCapabilities {
        partial_put: DavPartialPutCapability::ContentRangeBytes { precondition },
        ..DavWriteCapabilities::default()
    })
}

/// A strong entity tag for the whole test: the plans borrow it.
fn tag(value: &'static str) -> &'static DavEntityTag {
    Box::leak(Box::new(DavEntityTag::new(value).expect("entity tag")))
}

fn existing(etag: Option<&'static str>) -> DavPutResourceState<'static> {
    DavPutResourceState::File {
        etag: etag.map(tag),
        last_modified: None,
    }
}

#[test]
fn ordinary_put_selects_replace_create_modes_and_expected_length_precedence() {
    let snapshot = ordinary_put_snapshot();
    let mut headers = HeaderMap::new();
    headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
    headers.insert(CONTENT_LENGTH, HeaderValue::from_static("4"));
    headers.insert("X-Expected-Entity-Length", HeaderValue::from_static("8"));
    let plan =
        plan_put_request(&snapshot, &headers, DavPutResourceState::Missing).expect("PUT plan");
    assert_eq!(plan.resource_before, Existence::Missing);
    assert_eq!(plan.content_length_hint, Some(8));
    assert_eq!(plan.write, DavPutWritePlan::Replace);

    headers.insert(
        "X-Expected-Entity-Length",
        HeaderValue::from_static("invalid"),
    );
    let plan =
        plan_put_request(&snapshot, &headers, DavPutResourceState::Missing).expect("fallback plan");
    assert_eq!(plan.content_length_hint, Some(4));
}

#[test]
fn put_requires_the_method_and_rejects_undeclared_partial_write_headers() {
    let disabled = plan_capabilities::<Planner>(DavCapabilityDeclaration::new(
        DavResourceState::File,
        DavMethodSet::from_methods(&[DavMethod::Options]),
    ))
    .expect("snapshot without PUT");
    assert!(matches!(
        plan_put_request(&disabled, &HeaderMap::new(), existing(None)),
        Err(DavPutPlanError::MethodNotAllowed)
    ));
    let response = put_plan_error_response(&disabled, &DavPutPlanError::MethodNotAllowed);
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers.get("Allow").unwrap(), "OPTIONS");
    assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");

    let snapshot = ordinary_put_snapshot();
    for (name, value) in [
        (CONTENT_RANGE, "bytes 0-3/10"),
        (
            http::header::HeaderName::from_static("x-update-range"),
            "0-3",
        ),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_static(value));
        let error = plan_put_request(&snapshot, &headers, existing(Some("v1")))
            .expect_err("undeclared partial write must be rejected");
        let response = put_plan_error_response(&snapshot, &error);
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
    }
}

/// RFC 9110 §13.1: every precondition binds the write to the state it was evaluated against: an
/// unmapped target stays unmapped, an existing representation unchanged. `If-Match: *` alone asks
/// only for some representation (§13.1.1). An entity tag in an untagged `If` list is the `WebDAV`
/// form of the same guard (RFC 4918 §10.4); a tagged list binds nothing.
#[test]
fn rfc9110_13_1_put_binds_its_write_to_the_evaluated_state() {
    use WriteTarget::{Dated, Missing};
    for (headers, if_header, target, expected) in [
        (&[][..], None, Dated, WriteCondition::CreateOrReplace),
        (&[][..], None, Missing, WriteCondition::CreateOrReplace),
        (
            &[(IF_MATCH, "*")][..],
            None,
            Dated,
            WriteCondition::ReplaceOnly,
        ),
        (
            &[(IF_MATCH, "\"v1\"")][..],
            None,
            Dated,
            WriteCondition::ReplaceUnchanged,
        ),
        (
            &[(IF_MATCH, "\"v0\", \"v1\"")][..],
            None,
            Dated,
            WriteCondition::ReplaceUnchanged,
        ),
        (
            &[(IF_NONE_MATCH, "*")][..],
            None,
            Missing,
            WriteCondition::CreateOnly,
        ),
        (
            &[(IF_NONE_MATCH, "\"v0\"")][..],
            None,
            Dated,
            WriteCondition::ReplaceUnchanged,
        ),
        (
            &[(IF_NONE_MATCH, "\"v0\"")][..],
            None,
            Missing,
            WriteCondition::CreateOnly,
        ),
        (
            &[(IF_UNMODIFIED_SINCE, "Fri, 01 Jan 2100 00:00:00 GMT")][..],
            None,
            Dated,
            WriteCondition::ReplaceUnchanged,
        ),
        (
            &[
                (IF_MATCH, "*"),
                (IF_UNMODIFIED_SINCE, "Fri, 01 Jan 2100 00:00:00 GMT"),
            ][..],
            None,
            Dated,
            WriteCondition::ReplaceUnchanged,
        ),
        (
            &[][..],
            Some("([\"v1\"])"),
            Dated,
            WriteCondition::ReplaceUnchanged,
        ),
        (
            &[][..],
            Some("(Not [\"v0\"])"),
            Missing,
            WriteCondition::CreateOnly,
        ),
        (
            &[][..],
            Some("(<urn:uuid:lock>)"),
            Dated,
            WriteCondition::CreateOrReplace,
        ),
        (
            &[][..],
            Some("</webdav/other> ([\"v1\"])"),
            Dated,
            WriteCondition::CreateOrReplace,
        ),
    ] {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(name, HeaderValue::from_static(value));
        }
        let if_header = if_header.map(|value| {
            let mut headers = HeaderMap::new();
            headers.insert("If", HeaderValue::from_static(value));
            crate::wire::headers::parse_if_header(&headers)
                .expect("If grammar")
                .expect("an If header")
        });
        assert_eq!(
            write_condition(&map, if_header.as_ref(), target),
            expected,
            "{headers:?} {if_header:?} {target:?}"
        );
    }
}

/// RFC 9110 §13.1.4: a resource without a modification time ignores `If-Unmodified-Since`, so it
/// binds no version and the write is an ordinary create-or-replace.
#[test]
fn rfc9110_13_1_4_if_unmodified_since_without_a_modification_time_binds_nothing() {
    let mut headers = HeaderMap::new();
    headers.insert(
        IF_UNMODIFIED_SINCE,
        HeaderValue::from_static("Fri, 01 Jan 2100 00:00:00 GMT"),
    );
    assert_eq!(
        write_condition(&headers, None, WriteTarget::Undated),
        WriteCondition::CreateOrReplace
    );
}

#[test]
fn partial_put_parses_exact_inclusive_ranges_without_allocating_a_body() {
    let snapshot = partial_put_snapshot(DavWritePrecondition::Optional);
    for (raw, offset, length, complete_length) in [
        ("bytes 0-0/1", 0, 1, Some(1)),
        ("bytes 0-3/10", 0, 4, Some(10)),
        ("bytes 4-9/*", 4, 6, None),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, HeaderValue::from_static(raw));
        let plan =
            plan_put_request(&snapshot, &headers, existing(Some("v1"))).expect("valid partial PUT");
        assert_eq!(plan.content_length_hint, Some(length));
        assert_eq!(plan.resource_before, Existence::Exists);
        assert!(matches!(
            plan.write,
            DavPutWritePlan::Partial(partial)
                if partial.offset == offset
                    && partial.length == length
                    && partial.complete_length == complete_length
        ));
    }
}

#[test]
fn partial_put_rejects_every_invalid_content_range_boundary() {
    let snapshot = partial_put_snapshot(DavWritePrecondition::Optional);
    for raw in [
        "bytes */10",
        "bytes 4-3/10",
        "bytes 0-9/9",
        "bytes 0-9/8",
        "bytes 0-18446744073709551615/*",
        "items 0-3/10",
        "bytes 0-3",
        "bytes 0-3/18446744073709551616",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_RANGE,
            HeaderValue::from_str(raw).expect("header-safe invalid range"),
        );
        let error = plan_put_request(&snapshot, &headers, existing(Some("v1")))
            .expect_err("invalid Content-Range must fail");
        assert!(matches!(
            error,
            DavPutPlanError::Protocol(ref protocol)
                if protocol.kind() == DavProtocolErrorKind::BadRequest
        ));
    }

    let mut repeated = HeaderMap::new();
    repeated.append(CONTENT_RANGE, HeaderValue::from_static("bytes 0-1/4"));
    repeated.append(CONTENT_RANGE, HeaderValue::from_static("bytes 2-3/4"));
    assert!(matches!(
        plan_put_request(&snapshot, &repeated, existing(Some("v1"))),
        Err(DavPutPlanError::Protocol(_))
    ));

    let mut non_utf8 = HeaderMap::new();
    non_utf8.insert(
        CONTENT_RANGE,
        HeaderValue::from_bytes(b"bytes 0-1/\xff").expect("opaque header bytes"),
    );
    assert!(matches!(
        plan_put_request(&snapshot, &non_utf8, existing(Some("v1"))),
        Err(DavPutPlanError::Protocol(_))
    ));
}

#[test]
fn partial_put_validates_declared_body_length_and_existing_target() {
    let snapshot = partial_put_snapshot(DavWritePrecondition::Optional);
    let mut mismatch = HeaderMap::new();
    mismatch.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 2-5/10"));
    mismatch.insert(CONTENT_LENGTH, HeaderValue::from_static("3"));
    assert!(matches!(
        plan_put_request(&snapshot, &mismatch, existing(Some("v1"))),
        Err(DavPutPlanError::Protocol(_))
    ));

    mismatch.insert(CONTENT_LENGTH, HeaderValue::from_static("4"));
    assert!(
        plan_put_request(&snapshot, &mismatch, existing(Some("v1"))).is_ok(),
        "exact body length is accepted"
    );

    let mut invalid_length = HeaderMap::new();
    invalid_length.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 2-5/10"));
    invalid_length.insert(CONTENT_LENGTH, HeaderValue::from_static("invalid"));
    assert!(matches!(
        plan_put_request(&snapshot, &invalid_length, existing(Some("v1"))),
        Err(DavPutPlanError::Protocol(_))
    ));

    let mut range = HeaderMap::new();
    range.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-0/*"));
    let error = plan_put_request(&snapshot, &range, DavPutResourceState::Missing)
        .expect_err("partial PUT needs a current representation");
    assert!(matches!(error, DavPutPlanError::PartialTargetMissing));
    assert_eq!(
        put_plan_error_response(&snapshot, &error).status,
        StatusCode::CONFLICT
    );
}

#[test]
fn partial_put_can_require_a_matching_strong_if_match() {
    let snapshot = partial_put_snapshot(DavWritePrecondition::RequireStrongIfMatch);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-0/2"));

    for raw in [None, Some("*"), Some("W/\"v1\"")] {
        match raw {
            Some(raw) => {
                headers.insert(IF_MATCH, HeaderValue::from_str(raw).expect("If-Match"));
            }
            None => {
                headers.remove(IF_MATCH);
            }
        }
        let error = plan_put_request(&snapshot, &headers, existing(Some("v1")))
            .expect_err("strong If-Match is required");
        assert!(matches!(error, DavPutPlanError::PreconditionRequired));
        assert_eq!(
            put_plan_error_response(&snapshot, &error).status,
            StatusCode::PRECONDITION_REQUIRED
        );
    }

    headers.insert(IF_MATCH, HeaderValue::from_static("\"other\""));
    assert!(matches!(
        plan_put_request(&snapshot, &headers, existing(Some("v1"))),
        Err(DavPutPlanError::PreconditionFailed(_))
    ));

    headers.insert(IF_MATCH, HeaderValue::from_static("\"v1\""));
    assert!(plan_put_request(&snapshot, &headers, existing(Some("v1"))).is_ok());

    headers.insert(IF_MATCH, HeaderValue::from_static("bare-etag"));
    assert!(matches!(
        plan_put_request(&snapshot, &headers, existing(Some("v1"))),
        Err(DavPutPlanError::Protocol(_))
    ));
}

/// `X-Update-Range` is the sabre/dav PATCH header (<https://sabre.io/dav/http-patch/>), never a PUT
/// one: a PUT carrying it is 400, declared or not, instead of replacing the whole representation
/// with a fragment.
#[test]
fn x_update_range_on_a_put_is_400() {
    for writes in [
        DavWriteCapabilities::default(),
        DavWriteCapabilities {
            private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
                precondition: DavWritePrecondition::Optional,
            },
            ..DavWriteCapabilities::default()
        },
    ] {
        let methods: &[DavMethod] =
            if writes.private_update_range == DavPrivateUpdateRangeCapability::Disabled {
                &[DavMethod::Options, DavMethod::Put]
            } else {
                &[DavMethod::Options, DavMethod::Put, DavMethod::Patch]
            };
        let snapshot = plan_capabilities::<Planner>({
            let mut declaration = DavCapabilityDeclaration::new(
                DavResourceState::File,
                DavMethodSet::from_methods(methods),
            );
            declaration.writes = writes;
            declaration
        })
        .expect("snapshot");
        let mut headers = HeaderMap::new();
        headers.insert("X-Update-Range", HeaderValue::from_static("bytes=0-3"));
        assert!(matches!(
            plan_put_request(&snapshot, &headers, existing(Some("v1"))),
            Err(DavPutPlanError::Protocol(_))
        ));
    }
}

#[test]
fn put_plan_enforces_etag_preconditions_and_collection_target() {
    let snapshot = ordinary_put_snapshot();
    let mut headers = HeaderMap::new();
    headers.insert(IF_MATCH, HeaderValue::from_static("*"));
    let error = plan_put_request(&snapshot, &headers, DavPutResourceState::Missing)
        .expect_err("If-Match star requires an existing resource");
    assert!(matches!(error, DavPutPlanError::PreconditionFailed(_)));

    let mut headers = HeaderMap::new();
    headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
    let error = plan_put_request(
        &snapshot,
        &headers,
        DavPutResourceState::File {
            etag: Some(tag("a")),
            last_modified: Some(std::time::SystemTime::UNIX_EPOCH),
        },
    )
    .expect_err("If-None-Match star rejects an existing resource");
    assert!(matches!(error, DavPutPlanError::PreconditionFailed(_)));

    let mut collection_headers = HeaderMap::new();
    collection_headers.insert(CONTENT_RANGE, HeaderValue::from_static("invalid"));
    assert!(matches!(
        plan_put_request(
            &snapshot,
            &collection_headers,
            DavPutResourceState::Collection
        ),
        Err(DavPutPlanError::CollectionTarget)
    ));
    let response = put_plan_error_response(&snapshot, &DavPutPlanError::CollectionTarget);
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers.get("Allow").unwrap(), "OPTIONS, PUT");
    assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
}

#[test]
fn put_success_response_selects_created_or_no_content() {
    let snapshot = ordinary_put_snapshot();
    let path = DavPath::new("/space file.txt").expect("path");
    let created_plan = plan_put_request(&snapshot, &HeaderMap::new(), DavPutResourceState::Missing)
        .expect("created plan");
    let created = put_success_response(&created_plan, "/webdav", &path).expect("created response");
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(
        created.headers.get(CONTENT_LOCATION).unwrap(),
        "/webdav/space%20file.txt"
    );

    let replaced_plan =
        plan_put_request(&snapshot, &HeaderMap::new(), existing(None)).expect("replace plan");
    let replaced =
        put_success_response(&replaced_plan, "/webdav", &path).expect("replace response");
    assert_eq!(replaced.status, StatusCode::NO_CONTENT);
    assert!(replaced.headers.get(CONTENT_LOCATION).is_none());
}

#[test]
fn put_plan_applies_if_unmodified_since_and_retains_validators_on_412() {
    let snapshot = ordinary_put_snapshot();
    let mut headers = HeaderMap::new();
    headers.insert(
        IF_UNMODIFIED_SINCE,
        HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"),
    );
    let error = plan_put_request(
        &snapshot,
        &headers,
        DavPutResourceState::File {
            etag: Some(tag("v1")),
            last_modified: Some(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1),
            ),
        },
    )
    .expect_err("stale PUT should fail");
    let response = put_plan_error_response(&snapshot, &error);
    assert_eq!(response.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(response.headers.get(ETAG).expect("ETag"), "\"v1\"");
    assert_eq!(
        response
            .headers
            .get("Last-Modified")
            .expect("Last-Modified"),
        "Thu, 01 Jan 1970 00:00:01 GMT"
    );
}

#[test]
fn put_plan_preserves_protocol_and_representation_error_boundaries() {
    let snapshot = ordinary_put_snapshot();
    let mut malformed = HeaderMap::new();
    malformed.insert(IF_MATCH, HeaderValue::from_static("bare-etag"));
    let protocol_error = plan_put_request(&snapshot, &malformed, DavPutResourceState::Missing)
        .expect_err("malformed If-Match should fail");
    assert!(matches!(
        &protocol_error,
        DavPutPlanError::Protocol(error)
            if error.kind() == DavProtocolErrorKind::BadRequest
    ));
    let response = put_plan_error_response(&snapshot, &protocol_error);
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
    // A modification time an HTTP-date cannot carry (before 1970) cannot be compared.
    let mut conditional = HeaderMap::new();
    conditional.insert(
        IF_UNMODIFIED_SINCE,
        HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"),
    );
    let representation_error = plan_put_request(
        &snapshot,
        &conditional,
        DavPutResourceState::File {
            etag: None,
            last_modified: std::time::SystemTime::UNIX_EPOCH
                .checked_sub(std::time::Duration::from_secs(1)),
        },
    )
    .expect_err("an unrenderable modification time cannot be compared");
    assert!(matches!(
        representation_error,
        DavPutPlanError::InvalidRepresentation
    ));
    let response = put_plan_error_response(&snapshot, &representation_error);
    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers.get("Cache-Control").unwrap(), "no-store");
}
