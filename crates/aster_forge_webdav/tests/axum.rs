//! Contract tests for the `axum` integration layer: request body policies, how a body read
//! failure is classified, and the HTTP status each outcome maps to.

#![cfg(feature = "axum")]

use std::{error::Error, fmt};

use aster_forge_webdav::{
    transport::axum::DavPreparedBody,
    transport::axum::prepare_request_body,
    wire::request::DavBodyPolicy,
    wire::response::{DavBodyError, body_error_response},
};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{DefaultBodyLimit, Request},
    response::Response,
    routing::any,
};
use http::{StatusCode, header::CACHE_CONTROL};
use http_body_util::Limited;
use tower::ServiceExt;

type BodyChunk = Result<Bytes, Box<dyn Error + Send + Sync>>;

/// A read error whose text claims a length limit but whose type is not one.
#[derive(Debug)]
struct LengthLimitImpostor;

impl fmt::Display for LengthLimitImpostor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("length limit exceeded")
    }
}

impl Error for LengthLimitImpostor {}

fn request(body: Body) -> Request {
    Request::builder()
        .uri("/dav/file")
        .body(body)
        .expect("test request")
}

fn chunked(chunks: Vec<BodyChunk>) -> Body {
    Body::from_stream(futures::stream::iter(chunks))
}

fn read_failure() -> BodyChunk {
    Err(Box::new(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "client went away",
    )))
}

fn impostor() -> BodyChunk {
    Err(Box::new(LengthLimitImpostor))
}

async fn prepare(policy: DavBodyPolicy, body: Body) -> Result<DavPreparedBody, DavBodyError> {
    prepare_request_body(policy, request(body)).await
}

async fn xml(maximum: usize, body: Body) -> Result<Vec<u8>, DavBodyError> {
    match prepare(DavBodyPolicy::BoundedXml { maximum }, body).await? {
        DavPreparedBody::Xml(bytes) => Ok(bytes),
        DavPreparedBody::None | DavPreparedBody::Bytes(_) => panic!("expected an XML body"),
    }
}

async fn bytes(maximum: usize, body: Body) -> Result<Vec<u8>, DavBodyError> {
    match prepare(DavBodyPolicy::Bounded { maximum }, body).await? {
        DavPreparedBody::Bytes(bytes) => Ok(bytes),
        DavPreparedBody::None | DavPreparedBody::Xml(_) => panic!("expected an opaque body"),
    }
}

async fn empty(body: Body) -> Result<(), DavBodyError> {
    match prepare(DavBodyPolicy::Empty, body).await? {
        DavPreparedBody::None => Ok(()),
        DavPreparedBody::Xml(_) | DavPreparedBody::Bytes(_) => panic!("expected no body"),
    }
}

/// Serves one route that applies `policy` behind axum's `DefaultBodyLimit::max(upstream)`, the
/// way a product handler does when it opts into the router-wide limit with `with_limited_body`.
/// A body error becomes the crate's protocol response; a collected body is echoed back.
fn limited_router(policy: DavBodyPolicy, upstream: usize) -> Router {
    Router::new()
        .route(
            "/dav/file",
            any(move |request: Request| async move {
                let request = axum::RequestExt::with_limited_body(request);
                route_response(prepare_request_body(policy, request).await)
            }),
        )
        .layer(DefaultBodyLimit::max(upstream))
}

/// Serves `policy` without any upstream limit.
fn unlimited_router(policy: DavBodyPolicy) -> Router {
    Router::new().route(
        "/dav/file",
        any(move |request: Request| async move {
            route_response(prepare_request_body(policy, request).await)
        }),
    )
}

fn route_response(prepared: Result<DavPreparedBody, DavBodyError>) -> Response {
    match prepared {
        Ok(DavPreparedBody::None) => Response::new(Body::empty()),
        Ok(DavPreparedBody::Xml(bytes) | DavPreparedBody::Bytes(bytes)) => {
            Response::new(Body::from(bytes))
        }
        Err(error) => {
            aster_forge_webdav::transport::axum::into_response(body_error_response(error))
        }
    }
}

async fn send(router: Router, body: Body) -> (StatusCode, Option<String>, Bytes) {
    let response = router.oneshot(request(body)).await.expect("infallible");
    let status = response.status();
    let cache_control = response
        .headers()
        .get(CACHE_CONTROL)
        .map(|value| value.to_str().expect("ASCII header").to_owned());
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    (status, cache_control, body)
}

#[tokio::test]
async fn bounded_body_exactly_at_the_limit_is_accepted() {
    assert_eq!(xml(4, Body::from("1234")).await, Ok(b"1234".to_vec()));
    assert_eq!(bytes(4, Body::from("1234")).await, Ok(b"1234".to_vec()));
    assert_eq!(
        bytes(
            4,
            chunked(vec![
                Ok(Bytes::from_static(b"12")),
                Ok(Bytes::from_static(b"")),
                Ok(Bytes::from_static(b"34"))
            ])
        )
        .await,
        Ok(b"1234".to_vec())
    );
}

#[tokio::test]
async fn bounded_body_one_byte_over_the_limit_is_too_large() {
    assert_eq!(
        xml(4, Body::from("12345")).await,
        Err(DavBodyError::BodyTooLarge)
    );
    assert_eq!(
        bytes(4, Body::from("12345")).await,
        Err(DavBodyError::BodyTooLarge)
    );
}

#[tokio::test]
async fn zero_limit_accepts_only_an_empty_body() {
    assert_eq!(xml(0, Body::empty()).await, Ok(Vec::new()));
    assert_eq!(bytes(0, Body::empty()).await, Ok(Vec::new()));
    assert_eq!(
        bytes(
            0,
            chunked(vec![
                Ok(Bytes::from_static(b"")),
                Ok(Bytes::from_static(b""))
            ])
        )
        .await,
        Ok(Vec::new())
    );
    assert_eq!(
        xml(0, Body::from("x")).await,
        Err(DavBodyError::BodyTooLarge)
    );
    assert_eq!(
        bytes(0, Body::from("x")).await,
        Err(DavBodyError::BodyTooLarge)
    );
}

#[tokio::test]
async fn empty_body_under_a_bounded_policy_collects_nothing() {
    assert_eq!(xml(64, Body::empty()).await, Ok(Vec::new()));
    assert_eq!(bytes(64, Body::empty()).await, Ok(Vec::new()));
    assert_eq!(bytes(64, chunked(Vec::new())).await, Ok(Vec::new()));
}

#[tokio::test]
async fn chunked_body_crossing_the_limit_mid_stream_is_too_large_and_stops_reading() {
    assert_eq!(
        bytes(
            4,
            chunked(vec![
                Ok(Bytes::from_static(b"12")),
                Ok(Bytes::from_static(b"34")),
                Ok(Bytes::from_static(b"5"))
            ])
        )
        .await,
        Err(DavBodyError::BodyTooLarge)
    );
    assert_eq!(
        xml(
            4,
            chunked(vec![
                Ok(Bytes::from_static(b"123")),
                Ok(Bytes::from_static(b"45"))
            ])
        )
        .await,
        Err(DavBodyError::BodyTooLarge)
    );
    // The chunk that crosses the limit ends the read: the failure queued behind it is never
    // polled, so the outcome stays BodyTooLarge.
    assert_eq!(
        bytes(
            4,
            chunked(vec![
                Ok(Bytes::from_static(b"12")),
                Ok(Bytes::from_static(b"345")),
                read_failure()
            ])
        )
        .await,
        Err(DavBodyError::BodyTooLarge)
    );
}

#[tokio::test]
async fn genuine_read_failure_is_read_failed_under_every_reading_policy() {
    assert_eq!(
        xml(
            64,
            chunked(vec![Ok(Bytes::from_static(b"<D:")), read_failure()])
        )
        .await,
        Err(DavBodyError::ReadFailed)
    );
    assert_eq!(
        bytes(64, chunked(vec![read_failure()])).await,
        Err(DavBodyError::ReadFailed)
    );
    assert_eq!(
        empty(chunked(vec![read_failure()])).await,
        Err(DavBodyError::ReadFailed)
    );
}

#[tokio::test]
async fn read_error_that_only_says_length_limit_stays_read_failed() {
    assert_eq!(
        xml(
            64,
            chunked(vec![Ok(Bytes::from_static(b"<D:")), impostor()])
        )
        .await,
        Err(DavBodyError::ReadFailed)
    );
    assert_eq!(
        bytes(64, chunked(vec![impostor()])).await,
        Err(DavBodyError::ReadFailed)
    );
    // Wrapped one level deeper, so the claim also sits in the source chain's text.
    let wrapped: BodyChunk = Err(Box::new(std::io::Error::other(LengthLimitImpostor)));
    assert_eq!(
        bytes(64, chunked(vec![wrapped])).await,
        Err(DavBodyError::ReadFailed)
    );
    assert_eq!(
        empty(chunked(vec![impostor()])).await,
        Err(DavBodyError::ReadFailed)
    );
}

#[tokio::test]
async fn empty_policy_accepts_no_body_and_rejects_the_first_non_empty_chunk() {
    assert_eq!(empty(Body::empty()).await, Ok(()));
    assert_eq!(
        empty(chunked(vec![
            Ok(Bytes::from_static(b"")),
            Ok(Bytes::from_static(b""))
        ]))
        .await,
        Ok(())
    );
    assert_eq!(
        empty(Body::from("x")).await,
        Err(DavBodyError::BodyNotAllowed)
    );
    // A body longer than one byte is still a forbidden body, not a read failure.
    assert_eq!(
        empty(Body::from(vec![b'x'; 2 * 1024 * 1024])).await,
        Err(DavBodyError::BodyNotAllowed)
    );
    // The first non-empty chunk decides; the failure queued behind it is never polled.
    assert_eq!(
        empty(chunked(vec![
            Ok(Bytes::from_static(b"")),
            Ok(Bytes::from_static(b"xy")),
            read_failure()
        ]))
        .await,
        Err(DavBodyError::BodyNotAllowed)
    );
}

#[tokio::test]
async fn stream_and_unused_policies_read_nothing() {
    for policy in [DavBodyPolicy::Stream, DavBodyPolicy::Unused] {
        assert!(matches!(
            prepare(policy, chunked(vec![read_failure()])).await,
            Ok(DavPreparedBody::None)
        ));
    }
}

#[tokio::test]
async fn upstream_limit_found_deeper_in_the_source_chain_is_too_large() {
    // Two `Limited` wrappers, each boxed by `Body::new`: the inner limit's error reaches the
    // adapter two sources deep.
    let inner = Body::new(Limited::new(Body::from("12345"), 2));
    let outer = Body::new(Limited::new(inner, 1024));
    assert_eq!(bytes(64, outer).await, Err(DavBodyError::BodyTooLarge));

    let inner = Body::new(Limited::new(Body::from("12345"), 2));
    let outer = Body::new(Limited::new(inner, 1024));
    assert_eq!(empty(outer).await, Err(DavBodyError::BodyNotAllowed));
}

#[tokio::test]
async fn axum_default_body_limit_upstream_of_the_adapter_maps_to_413() {
    let policy = DavBodyPolicy::BoundedXml { maximum: 64 };
    let (status, cache_control, body) = send(limited_router(policy, 4), Body::from("1234")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache_control, None);
    assert_eq!(body, Bytes::from_static(b"1234"));

    let (status, cache_control, _) = send(limited_router(policy, 4), Body::from("12345")).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(cache_control.as_deref(), Some("no-store"));

    let (status, _, _) = send(
        limited_router(policy, 4),
        chunked(vec![
            Ok(Bytes::from_static(b"12")),
            Ok(Bytes::from_static(b"34")),
            Ok(Bytes::from_static(b"5")),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let (status, _, _) = send(limited_router(DavBodyPolicy::Empty, 0), Body::from("x")).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn body_outcomes_map_to_their_http_status() {
    let bounded = DavBodyPolicy::Bounded { maximum: 4 };

    let (status, cache_control, body) = send(unlimited_router(bounded), Body::from("1234")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache_control, None);
    assert_eq!(body, Bytes::from_static(b"1234"));

    let (status, cache_control, body) = send(unlimited_router(bounded), Body::from("12345")).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(cache_control.as_deref(), Some("no-store"));
    assert_eq!(body, Bytes::from_static(b"WebDAV request body too large"));

    let (status, cache_control, body) =
        send(unlimited_router(bounded), chunked(vec![read_failure()])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(cache_control.as_deref(), Some("no-store"));
    assert_eq!(body, Bytes::from_static(b"Failed to read request body"));

    let (status, _, _) = send(unlimited_router(bounded), chunked(vec![impostor()])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, cache_control, body) =
        send(unlimited_router(DavBodyPolicy::Empty), Body::from("xy")).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(cache_control.as_deref(), Some("no-store"));
    assert!(body.is_empty());
}

/// A streamed body (PUT) reaches the method runner chunk by chunk; a read failure ends it with
/// `ReadFailed`, and only a real length limit is `BodyTooLarge`.
#[tokio::test]
async fn a_streamed_body_arrives_chunk_by_chunk() {
    use futures::StreamExt;
    let chunks = aster_forge_webdav::transport::axum::body_stream(chunked(vec![
        Ok(Bytes::from_static(b"ab")),
        read_failure(),
    ]))
    .collect::<Vec<_>>()
    .await;
    assert_eq!(
        chunks,
        [Ok(Bytes::from_static(b"ab")), Err(DavBodyError::ReadFailed)]
    );

    let limited = Body::new(Limited::new(Body::from("abcdef"), 2));
    let chunks = aster_forge_webdav::transport::axum::body_stream(limited)
        .collect::<Vec<_>>()
        .await;
    assert_eq!(chunks.last(), Some(&Err(DavBodyError::BodyTooLarge)));

    let impostor = aster_forge_webdav::transport::axum::body_stream(chunked(vec![impostor()]))
        .collect::<Vec<_>>()
        .await;
    assert_eq!(impostor, [Err(DavBodyError::ReadFailed)]);
}

/// The stream error of type `E` that an Axum body error carries, found in its source chain.
fn stream_error_in<'a, E: Error + 'static>(error: &'a (dyn Error + 'static)) -> Option<&'a E> {
    let mut source = Some(error);
    while let Some(current) = source {
        if let Some(found) = current
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<E>())
        {
            return Some(found);
        }
        source = current.source();
    }
    None
}

#[tokio::test]
async fn a_failing_response_stream_keeps_its_typed_error_in_the_body_error() {
    use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};
    use aster_forge_webdav::wire::multistatus::{
        DavMultiStatusError, DavMultiStatusErrorKind, DavMultiStatusLimits,
        DavMultiStatusSourceError, multistatus_stream_response,
    };
    use aster_forge_webdav::wire::response::{DavResponse, DavResponseBody};

    let failure = DavBackendError::new(DavBackendErrorKind::Forbidden);
    let mut response = DavResponse::empty(http::StatusCode::OK);
    response.body =
        DavResponseBody::Stream(Box::pin(futures::stream::iter([Err(failure.clone())])));
    let response = aster_forge_webdav::transport::axum::into_response(response);
    let error = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect_err("a failing content stream ends the body with an error");
    assert_eq!(stream_error_in::<DavBackendError>(&error), Some(&failure));

    let response = multistatus_stream_response(
        futures::stream::iter([Err(DavMultiStatusSourceError::Cancelled)]),
        DavMultiStatusLimits::default(),
    )
    .expect("failure response shell");
    let response = aster_forge_webdav::transport::axum::into_response(response);
    let error = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect_err("a failing Multi-Status stream ends the body with an error");
    let found = stream_error_in::<DavMultiStatusError>(&error).expect("typed Multi-Status error");
    assert_eq!(found.kind, DavMultiStatusErrorKind::Cancelled);
}
