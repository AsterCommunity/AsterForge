//! Partial updates run in Forge, through the range write of [`DavWriteSystem`]:
//!
//! - a `Content-Range` PUT, [RFC 9110 §14.5](https://www.rfc-editor.org/rfc/rfc9110#section-14.5)
//!   ("Partial PUT"), with the `Content-Range` grammar of
//!   [§14.4](https://www.rfc-editor.org/rfc/rfc9110#section-14.4);
//! - the sabre/dav partial update, a PATCH ([RFC 5789](https://www.rfc-editor.org/rfc/rfc5789))
//!   with `Content-Type: application/x-sabredav-partialupdate` and `X-Update-Range`. **Not an
//!   RFC**: its only specification is the sabre/dav documentation, "HTTP PATCH support",
//!   <https://sabre.io/dav/http-patch/>, whose example table these tests replay.
//!
//! [`DavWriteSystem`]: aster_forge_webdav::ports::backend::DavWriteSystem

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_webdav::{
    discovery::capability::{
        DavCapabilityDeclaration, DavCapabilitySnapshot, DavPartialPutCapability,
        DavPrivateUpdateRangeCapability, DavResourceState, DavWriteCapabilities,
        DavWritePrecondition, plan_capabilities,
    },
    methods::{patch::patch, put::put},
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavLockScope, DavRequestResource, DavResolve,
    },
    ports::credential::{DavPrincipal, DavPrincipalId},
    wire::headers::DavTreeDepth,
    wire::request::{DavMethod, DavMethodSet, DavRequestHead, DavRequestOrigin},
    wire::response::{DavBodyError, DavResponse, DavResponseBody},
};
use bytes::Bytes;
use futures::executor::block_on;
use http::StatusCode;
use http::header::{HeaderMap, HeaderName, HeaderValue};

#[path = "support/profile.rs"]
mod profile;
use profile::Unlimited;

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend's lock and MKCOL helpers serve the other suites"
)]
mod memory;

use memory::{Call, Memory, held};

const PREFIX: &str = "/webdav";
const NO_CALLS: [Call; 0] = [];
const PARTIAL_UPDATE: &str = "application/x-sabredav-partialupdate";

/// A file that declares `writes`, with PATCH among its methods when the sabre/dav partial update
/// is declared (a PATCH without a format is no valid declaration).
fn snapshot(writes: DavWriteCapabilities) -> DavCapabilitySnapshot {
    let methods: &[DavMethod] =
        if writes.private_update_range == DavPrivateUpdateRangeCapability::Disabled {
            &[DavMethod::Options, DavMethod::Put]
        } else {
            &[DavMethod::Options, DavMethod::Put, DavMethod::Patch]
        };
    let mut declaration =
        DavCapabilityDeclaration::new(DavResourceState::File, DavMethodSet::from_methods(methods));
    declaration.writes = writes;
    plan_capabilities::<Unlimited>(declaration).expect("capability snapshot")
}

fn partial_put(precondition: DavWritePrecondition) -> DavCapabilitySnapshot {
    snapshot(DavWriteCapabilities {
        partial_put: DavPartialPutCapability::ContentRangeBytes { precondition },
        private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange { precondition },
    })
}

fn send(
    memory: &Memory,
    snapshot: &DavCapabilitySnapshot,
    method: DavMethod,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<Result<&'static [u8], DavBodyError>>,
) -> DavResponse {
    let origin = "https://dav.example"
        .parse::<DavRequestOrigin>()
        .expect("origin");
    let uri: http::Uri = format!("{PREFIX}{path}").parse().expect("request URI");
    let target = DavRequestHead::parse_target(&uri, PREFIX, &origin).expect("request target");
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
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
    let body = futures::stream::iter(body.into_iter().map(|chunk| chunk.map(Bytes::from_static)));
    let alice = DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"));
    block_on(async {
        let resolved = memory
            .resolve(head.target())
            .await
            .expect("the memory backend resolves every path");
        let request = DavRequestResource::bind(&head, resolved).expect("the request's own path");
        match method {
            DavMethod::Put => put(memory, memory, &request, alice, snapshot, body, PREFIX).await,
            _ => patch(memory, memory, &request, alice, snapshot, body, PREFIX).await,
        }
    })
}

/// A memory with `/file.txt` holding `1234567890`, entity tag `v1`.
fn ten_bytes() -> Memory {
    let memory = Memory::new(&["/docs"], &["/file.txt"]);
    memory.put_content("/file.txt", b"1234567890");
    memory
}

fn content(memory: &Memory) -> Vec<u8> {
    memory.file("/file.txt").expect("the file").1
}

/// RFC 9110 §14.5: a partial PUT "requests that the state of the target resource be partly
/// replaced with the enclosed content at an offset and length indicated by the Content-Range
/// value". The backend gets one range write, at the offset, committed by `finish`.
#[test]
fn rfc9110_14_5_a_partial_put_replaces_the_named_range() {
    let memory = ten_bytes();
    let response = send(
        &memory,
        &partial_put(DavWritePrecondition::Optional),
        DavMethod::Put,
        "/file.txt",
        &[("Content-Range", "bytes 2-5/10")],
        vec![Ok(b"--"), Ok(b"--")],
    );
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(content(&memory), b"12----7890");
    assert_eq!(
        memory.calls(),
        [
            Call::OpenRangeWrite {
                path: "/file.txt".to_owned(),
                mode: "ReplaceOnly".to_owned(),
            },
            Call::WriteAt {
                offset: 2,
                bytes: 2
            },
            Call::WriteAt {
                offset: 4,
                bytes: 2
            },
            Call::Finish,
        ]
    );
}

/// RFC 9110 §14.5: "An origin server SHOULD respond with a 400 (Bad Request) status code if it
/// receives Content-Range on a PUT for a target resource that does not support partial PUT".
#[test]
fn rfc9110_14_5_an_undeclared_partial_put_is_400() {
    let memory = ten_bytes();
    let response = send(
        &memory,
        &snapshot(DavWriteCapabilities::default()),
        DavMethod::Put,
        "/file.txt",
        &[("Content-Range", "bytes 2-5/10")],
        vec![Ok(b"----")],
    );
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(content(&memory), b"1234567890");
    assert_eq!(memory.calls(), NO_CALLS);
}

/// RFC 9110 §14.5 names an offset "relative to the current selected representation": with none,
/// there is nothing to update in part, and Forge answers 409 (a conflict with the resource's
/// state, RFC 9110 §15.5.10), never a creation from a fragment.
#[test]
fn rfc9110_14_5_a_partial_put_of_a_missing_resource_is_409() {
    let memory = ten_bytes();
    let response = send(
        &memory,
        &partial_put(DavWritePrecondition::Optional),
        DavMethod::Put,
        "/docs/new.txt",
        &[("Content-Range", "bytes 0-3/4")],
        vec![Ok(b"----")],
    );
    assert_eq!(response.status, StatusCode::CONFLICT);
    assert!(!memory.has_file("/docs/new.txt"));
}

/// The content must fill exactly the range it declares; a body that yields more or fewer bytes is
/// abandoned with 400 and nothing changes.
#[test]
fn a_body_that_does_not_fill_its_range_is_400_and_changes_nothing() {
    for body in [vec![Ok(b"--".as_slice())], vec![Ok(b"------".as_slice())]] {
        let memory = ten_bytes();
        let response = send(
            &memory,
            &partial_put(DavWritePrecondition::Optional),
            DavMethod::Put,
            "/file.txt",
            &[("Content-Range", "bytes 2-5/10")],
            body,
        );
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert_eq!(content(&memory), b"1234567890");
        assert_eq!(memory.calls().last(), Some(&Call::Abort));
    }
}

/// RFC 9110 §13.1.1: a conditional partial update is bound to the representation it was
/// evaluated against, checked where it commits; a write committed during the upload makes it 412.
/// A product that requires a strong `If-Match` (RFC 6585 §3) gets 428 without one.
#[test]
fn rfc9110_13_1_1_a_conditional_partial_update_is_bound_to_the_evaluated_version() {
    for (method, headers) in [
        (
            DavMethod::Put,
            vec![("Content-Range", "bytes 2-5/10"), ("If-Match", "\"v1\"")],
        ),
        (
            DavMethod::Patch,
            vec![
                ("Content-Type", PARTIAL_UPDATE),
                ("Content-Length", "4"),
                ("X-Update-Range", "bytes=2-5"),
                ("If-Match", "\"v1\""),
            ],
        ),
    ] {
        let mut memory = ten_bytes();
        memory.commit_during_upload = Some("v9");
        let response = send(
            &memory,
            &partial_put(DavWritePrecondition::RequireStrongIfMatch),
            method,
            "/file.txt",
            &headers,
            vec![Ok(b"----")],
        );
        assert_eq!(
            response.status,
            StatusCode::PRECONDITION_FAILED,
            "{method:?}"
        );
        assert_eq!(content(&memory), b"concurrent", "{method:?}");

        let memory = ten_bytes();
        let unconditional = headers
            .iter()
            .copied()
            .filter(|(name, _)| *name != "If-Match")
            .collect::<Vec<_>>();
        let response = send(
            &memory,
            &partial_put(DavWritePrecondition::RequireStrongIfMatch),
            method,
            "/file.txt",
            &unconditional,
            vec![Ok(b"----")],
        );
        assert_eq!(
            response.status,
            StatusCode::PRECONDITION_REQUIRED,
            "{method:?}"
        );
        assert_eq!(memory.calls(), NO_CALLS, "{method:?}");
    }
}

/// RFC 4918 §7.4: a partial update changes the resource, so its lock's token is needed: 423.
#[test]
fn rfc4918_7_4_a_partial_update_needs_the_lock_token() {
    for (method, headers) in [
        (DavMethod::Put, vec![("Content-Range", "bytes 2-5/10")]),
        (
            DavMethod::Patch,
            vec![
                ("Content-Type", PARTIAL_UPDATE),
                ("Content-Length", "4"),
                ("X-Update-Range", "bytes=2-5"),
            ],
        ),
    ] {
        let memory = ten_bytes();
        memory.hold(held(
            "urn:uuid:bob",
            "/file.txt",
            "bob",
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
        ));
        let response = send(
            &memory,
            &partial_put(DavWritePrecondition::Optional),
            method,
            "/file.txt",
            &headers,
            vec![Ok(b"----")],
        );
        assert_eq!(response.status, StatusCode::LOCKED, "{method:?}");
        assert_eq!(memory.calls(), NO_CALLS, "{method:?}");
    }
}

/// sabre/dav, "More examples": the file holds `1234567890`, the body is four dashes, and each
/// `X-Update-Range` gives the listed result ("we used dots (.) to represent what are actually
/// NULL bytes"). Success is 204 ("200 or 204").
#[test]
fn sabredav_x_update_range_follows_the_documented_examples() {
    for (range, result) in [
        ("bytes=0-3", b"----567890".as_slice()),
        ("bytes=1-4", b"1----67890"),
        ("bytes=0-", b"----567890"),
        ("bytes=-4", b"123456----"),
        ("bytes=-2", b"12345678----"),
        ("bytes=2-", b"12----7890"),
        ("bytes=12-", b"1234567890\0\0----"),
        ("append", b"1234567890----"),
    ] {
        let memory = ten_bytes();
        let response = send(
            &memory,
            &partial_put(DavWritePrecondition::Optional),
            DavMethod::Patch,
            "/file.txt",
            &[
                ("Content-Type", PARTIAL_UPDATE),
                ("Content-Length", "4"),
                ("X-Update-Range", range),
            ],
            vec![Ok(b"----")],
        );
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{range}");
        assert_eq!(content(&memory), result, "{range}");
    }
}

/// sabre/dav, "Status codes": 400 for an invalid `X-Update-Range`, 411 without `Content-Length`,
/// 415 for another content type, 416 "if there was something wrong with the bytes". A PATCH
/// answered 415 lists the accepted formats in `Accept-Patch` (RFC 5789 §2.2).
#[test]
fn sabredav_x_update_range_refusals_have_the_documented_statuses() {
    for (headers, status) in [
        (
            vec![("Content-Type", PARTIAL_UPDATE), ("Content-Length", "4")],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                ("Content-Type", PARTIAL_UPDATE),
                ("Content-Length", "4"),
                ("X-Update-Range", "lines=1-2"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                ("Content-Type", PARTIAL_UPDATE),
                ("X-Update-Range", "bytes=0-3"),
            ],
            StatusCode::LENGTH_REQUIRED,
        ),
        (
            vec![
                ("Content-Type", "application/octet-stream"),
                ("Content-Length", "4"),
                ("X-Update-Range", "bytes=0-3"),
            ],
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        // The media type is compared whole, as sabre/dav compares it: a parameter makes it
        // another type.
        (
            vec![
                (
                    "Content-Type",
                    "application/x-sabredav-partialupdate; charset=utf-8",
                ),
                ("Content-Length", "4"),
                ("X-Update-Range", "bytes=0-3"),
            ],
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        // "the end offset must be greater or equal to the start offset"
        (
            vec![
                ("Content-Type", PARTIAL_UPDATE),
                ("Content-Length", "4"),
                ("X-Update-Range", "bytes=6-3"),
            ],
            StatusCode::RANGE_NOT_SATISFIABLE,
        ),
        // "a Content-Length not matching with what was sent as the start and end bytes"
        (
            vec![
                ("Content-Type", PARTIAL_UPDATE),
                ("Content-Length", "4"),
                ("X-Update-Range", "bytes=0-9"),
            ],
            StatusCode::RANGE_NOT_SATISFIABLE,
        ),
        // A start before the beginning of the file.
        (
            vec![
                ("Content-Type", PARTIAL_UPDATE),
                ("Content-Length", "4"),
                ("X-Update-Range", "bytes=-20"),
            ],
            StatusCode::RANGE_NOT_SATISFIABLE,
        ),
    ] {
        let memory = ten_bytes();
        let response = send(
            &memory,
            &partial_put(DavWritePrecondition::Optional),
            DavMethod::Patch,
            "/file.txt",
            &headers,
            vec![Ok(b"----")],
        );
        assert_eq!(response.status, status, "{headers:?}");
        assert_eq!(content(&memory), b"1234567890", "{headers:?}");
        if status == StatusCode::UNSUPPORTED_MEDIA_TYPE {
            assert_eq!(
                response.headers.get("Accept-Patch").expect("Accept-Patch"),
                PARTIAL_UPDATE
            );
        }
    }
}

/// The partial update runs only where it is declared (RFC 9110 §15.5.6: 405), changes an existing
/// representation only (RFC 5789 §2.2, "Resource not found": 404 for a patch document applied to
/// a non-existent resource), and never a collection (405).
#[test]
fn sabredav_x_update_range_needs_a_declared_existing_file() {
    let headers = [
        ("Content-Type", PARTIAL_UPDATE),
        ("Content-Length", "4"),
        ("X-Update-Range", "append"),
    ];
    for (writes, path, status) in [
        (
            DavWriteCapabilities::default(),
            "/file.txt",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            DavWriteCapabilities {
                private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
                    precondition: DavWritePrecondition::Optional,
                },
                ..DavWriteCapabilities::default()
            },
            "/docs/missing.txt",
            StatusCode::NOT_FOUND,
        ),
        (
            DavWriteCapabilities {
                private_update_range: DavPrivateUpdateRangeCapability::XUpdateRange {
                    precondition: DavWritePrecondition::Optional,
                },
                ..DavWriteCapabilities::default()
            },
            "/docs/",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let memory = ten_bytes();
        let declared = snapshot(writes);
        let response = send(
            &memory,
            &declared,
            DavMethod::Patch,
            path,
            &headers,
            vec![Ok(b"----")],
        );
        assert_eq!(response.status, status, "{path}");
        assert_eq!(memory.calls(), NO_CALLS, "{path}");
    }
}

/// sabre/dav: a server that supports the partial update "must also return
/// 'sabredav-partialupdate' in the 'DAV:' header"; RFC 5789 §3.1: `Accept-Patch` lists the media
/// type.
#[test]
fn sabredav_partial_update_is_advertised() {
    let snapshot = partial_put(DavWritePrecondition::Optional);
    let dav = snapshot
        .dav_header()
        .map(|value| value.to_str().expect("ASCII"));
    assert!(
        dav.is_some_and(|dav| dav.contains("sabredav-partialupdate")),
        "{dav:?}"
    );
    assert_eq!(
        snapshot.accept_patch_header().expect("Accept-Patch"),
        PARTIAL_UPDATE
    );
}

/// [RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6): a write that "fails because it
/// would exceed their quota" is 507, with an XML error body naming `DAV:quota-not-exceeded`. The
/// sabre/dav partial update refused by the commit answers as a PUT does, and the file keeps its
/// content.
#[test]
fn rfc4331_6_a_partial_update_over_quota_is_507_with_quota_not_exceeded() {
    let mut memory = ten_bytes();
    memory.finish_failure = Some(DavBackendError::new(DavBackendErrorKind::QuotaExceeded).into());
    let response = send(
        &memory,
        &partial_put(DavWritePrecondition::Optional),
        DavMethod::Patch,
        "/file.txt",
        &[
            ("Content-Type", PARTIAL_UPDATE),
            ("Content-Length", "4"),
            ("X-Update-Range", "append"),
        ],
        vec![Ok(b"----")],
    );
    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    let DavResponseBody::Bytes(xml) = &response.body else {
        panic!("a 507 with a precondition carries its XML body");
    };
    let xml = String::from_utf8(xml.to_vec()).expect("UTF-8");
    assert!(xml.contains("<D:quota-not-exceeded/>"), "{xml}");
    assert_eq!(content(&memory), b"1234567890");
}

/// [RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5): a partial update refused
/// by a server limit that is neither quota nor disk is a plain 507, with no precondition body.
#[test]
fn rfc4918_11_5_a_partial_update_over_a_storage_limit_is_a_plain_507() {
    let mut memory = ten_bytes();
    memory.finish_failure = Some(DavBackendError::new(DavBackendErrorKind::StorageLimit).into());
    let response = send(
        &memory,
        &partial_put(DavWritePrecondition::Optional),
        DavMethod::Patch,
        "/file.txt",
        &[
            ("Content-Type", PARTIAL_UPDATE),
            ("Content-Length", "4"),
            ("X-Update-Range", "append"),
        ],
        vec![Ok(b"----")],
    );
    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(matches!(response.body, DavResponseBody::Empty));
    assert_eq!(content(&memory), b"1234567890");
}
