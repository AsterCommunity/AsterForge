//! Each transport kind from a real reqwest failure, with fixed `Display` and `Debug` and the URL
//! kept out of every rendering and of the source chain.

use std::error::Error as _;
use std::time::Duration;

use super::{HttpClientBuildError, HttpTransportError, HttpTransportKind};
use crate::{BufferedHttpError, execute_reqwest_buffered_limited};

/// A token in every test URL, which no rendering may show.
const CANARY: &str = "canary-token";

/// Every rendering of `error` and of each link of its source chain, which must not show the
/// canary. Returns the chain's length.
fn assert_redacted(error: &dyn std::error::Error) -> usize {
    let mut links = 0;
    let mut link = Some(error);
    while let Some(current) = link {
        for text in [current.to_string(), format!("{current:?}")] {
            assert!(!text.contains(CANARY), "{text}");
        }
        links += 1;
        link = current.source();
    }
    links
}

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

    for error in [&refused, &timed_out, &unbuildable] {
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
    let _: &HttpClientBuildError = &error;
}

#[test]
fn the_kind_is_the_observers_classification() {
    use crate::HttpOutcome;

    for (kind, outcome) in [
        (HttpTransportKind::Timeout, HttpOutcome::Timeout),
        (HttpTransportKind::Connect, HttpOutcome::Connect),
        (HttpTransportKind::Request, HttpOutcome::Transport),
        (HttpTransportKind::Exchange, HttpOutcome::Transport),
    ] {
        assert_eq!(HttpOutcome::from(kind), outcome, "{kind:?}");
    }
}
