//! Each transport kind from a real reqwest failure, with fixed `Display` and `Debug` and the URL
//! kept out of every rendering and of the source chain.

#![expect(
    clippy::let_underscore_must_use,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::error::Error as _;
use std::time::Duration;

use tokio::io::AsyncReadExt as _;

use super::{HttpTransportError, HttpTransportKind};
use crate::test_support::{CANARY, assert_redacted};
use crate::{BufferedHttpError, HttpOutcome, execute_reqwest_buffered_limited};

/// A listener that accepts and never answers.
async fn silent_peer() -> (tokio::net::TcpListener, std::net::SocketAddr) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    (listener, address)
}

/// A port nothing listens on.
async fn closed_port() -> std::net::SocketAddr {
    let (listener, address) = silent_peer().await;
    drop(listener);
    address
}

/// A peer that accepts one connection, reads the request and closes it before any response.
async fn hanging_up_peer() -> std::net::SocketAddr {
    let (listener, address) = silent_peer().await;
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await;
        drop(socket);
    });
    address
}

async fn transport_of(client: &crate::HttpClient, url: String) -> HttpTransportError {
    let request = http::Request::get(url).body(Vec::new()).expect("request");
    match execute_reqwest_buffered_limited(client, request, 1024)
        .await
        .expect_err("the exchange fails")
    {
        BufferedHttpError::Transport(error) => error,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn each_kind_comes_from_reqwests_flags_with_fixed_text() {
    let client = crate::test_support::builder().build().expect("client");
    let refused = transport_of(
        &client,
        format!("http://{}/?token={CANARY}", closed_port().await),
    )
    .await;
    assert_eq!(refused.kind(), HttpTransportKind::Connect);
    assert_eq!(refused.to_string(), "the HTTP connection failed");

    let (_listener, address) = silent_peer().await;
    let impatient = crate::test_support::builder()
        .timeout(Duration::from_millis(200))
        .build()
        .expect("client");
    let timed_out = transport_of(&impatient, format!("http://{address}/?token={CANARY}")).await;
    assert_eq!(timed_out.kind(), HttpTransportKind::Timeout);
    assert_eq!(timed_out.to_string(), "the HTTP request timed out");

    // reqwest refuses a URL without a host when it builds the request: nothing is sent.
    let unbuildable = transport_of(&client, format!("/relative?token={CANARY}")).await;
    assert_eq!(unbuildable.kind(), HttpTransportKind::Request);
    assert_eq!(
        unbuildable.to_string(),
        "the HTTP request could not be built"
    );

    // Connected, sent, then the peer closed the connection before any response.
    let hung_up = transport_of(
        &client,
        format!("http://{}/?token={CANARY}", hanging_up_peer().await),
    )
    .await;
    assert_eq!(hung_up.kind(), HttpTransportKind::Exchange);
    assert_eq!(hung_up.to_string(), "the HTTP exchange failed");

    for error in [&refused, &timed_out, &unbuildable, &hung_up] {
        assert_eq!(
            format!("{error:?}"),
            format!("HttpTransportError {{ kind: {:?}, .. }}", error.kind())
        );
        assert!(
            assert_redacted(error) >= 2,
            "reqwest's error is the source: {error:?}"
        );
    }
}

/// The `reqwest::Error` that `HttpClient::execute` returns converts with the same classifier and
/// the same redaction, and the observer saw the same kind.
#[tokio::test]
async fn an_execute_error_converts_with_the_one_classifier() {
    #[derive(Default)]
    struct Last(std::sync::Mutex<Option<HttpOutcome>>);
    impl crate::HttpObserver for Last {
        fn observe(&self, observation: crate::HttpObservation) {
            *self.0.lock().expect("outcome") = Some(observation.outcome);
        }
    }
    let observer = std::sync::Arc::new(Last::default());
    let client = crate::test_support::builder()
        .observer(observer.clone())
        .build()
        .expect("client");
    let url = format!("http://{}/?token={CANARY}", closed_port().await);
    let request = reqwest::Request::new(reqwest::Method::GET, url.parse().expect("url"));
    let error = HttpTransportError::from(client.execute(request).await.expect_err("refused"));
    assert_eq!(error.kind(), HttpTransportKind::Connect);
    assert!(assert_redacted(&error) >= 2);
    assert_eq!(
        *observer.0.lock().expect("outcome"),
        Some(HttpOutcome::Failed(HttpTransportKind::Connect))
    );
}

#[test]
fn a_client_build_error_has_fixed_text_and_reqwests_error_as_its_source() {
    // An invalid user agent is the one configuration reqwest refuses at build time.
    let error = crate::test_support::builder()
        .user_agent("bad\nagent")
        .build()
        .expect_err("reqwest refuses the header value");
    assert_eq!(error.to_string(), "the HTTP client could not be configured");
    assert_eq!(format!("{error:?}"), "HttpClientBuildError { .. }");
    assert!(error.source().is_some());
}

/// The blocking builder reports the same error the same way.
#[cfg(feature = "blocking")]
#[test]
fn a_blocking_client_build_error_has_the_same_shape() {
    let error = crate::test_support::builder()
        .user_agent("bad\nagent")
        .build_blocking()
        .expect_err("reqwest refuses the header value");
    assert_eq!(error.to_string(), "the HTTP client could not be configured");
    assert_eq!(format!("{error:?}"), "HttpClientBuildError { .. }");
    assert!(error.source().is_some());
}
