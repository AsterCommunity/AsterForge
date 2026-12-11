//! Shared transport fixtures; each provider test must construct its own adapter first.
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Accept a request without responding and verify the injected deadline, always joining cleanup.
pub(super) async fn assert_injected_timeout(client: aster_forge_http::HttpClient) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (received_tx, mut received_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener
            .accept()
            .await
            .expect("timeout fixture must accept a connection");
        let mut bytes = [0; 2048];
        let len = socket
            .read(&mut bytes)
            .await
            .expect("timeout fixture must read a request");
        assert!(len > 0, "timeout fixture received EOF before request bytes");
        received_tx
            .send(())
            .expect("timeout fixture receiver must remain alive");
        std::future::pending::<()>().await;
        drop(socket);
    });
    // This generous guard detects a lost client deadline; it is never accepted as a client timeout.
    let result = tokio::time::timeout(Duration::from_secs(2), client.get(url).send()).await;
    // Snapshot receipt before cleanup without waiting on a server that may never have received I/O.
    let received = received_rx.try_recv();
    server.abort();
    let server_result = server.await;
    assert!(
        matches!(&server_result, Err(error) if error.is_cancelled()),
        "timeout fixture failed before cancellation: {server_result:?}; received={received:?}"
    );
    received.expect("fixture must receive request bytes before the injected client deadline");
    let error = result
        .expect("injected deadline must fire before the outer test guard")
        .expect_err("the fixture never sends headers, so a response cannot succeed");
    assert!(
        error.is_timeout(),
        "expected the injected transport timeout: {error}"
    );
}

/// An OIDC provider configuration the transport tests start from.
pub(crate) fn tests_for_transport_config() -> crate::provider::ExternalAuthProviderConfig {
    crate::provider::ExternalAuthProviderConfig {
        id: 1,
        key: "test-oidc".to_string(),
        provider_kind: crate::provider::ExternalAuthProviderKind::Oidc,
        protocol: crate::provider::ExternalAuthProtocol::Oidc,
        options: crate::provider::ExternalAuthProviderOptions::default(),
        issuer_url: Some("https://issuer.example.com".to_string()),
        authorization_url: None,
        token_url: None,
        userinfo_url: None,
        client_id: "client-id".to_string(),
        client_secret: Some("client-secret".to_string()),
        scopes: "openid email profile".to_string(),
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        outbound_http_user_agent: None,
        outbound_http_client: None,
    }
}

/// [`tests_for_transport_config`] whose issuer is `issuer`, reached through the test product's
/// client without a proxy.
#[cfg(feature = "oidc")]
pub(super) fn loopback_provider(issuer: String) -> crate::provider::ExternalAuthProviderConfig {
    let mut provider = tests_for_transport_config();
    provider.issuer_url = Some(issuer);
    provider.outbound_http_client = Some(http_builder().no_proxy().build().unwrap());
    provider
}

/// The problem of a discovery failure; any other error fails the test.
#[cfg(feature = "oidc")]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: any other error fails the test"
)]
pub(super) fn discovery_problem(error: &crate::ExternalAuthError) -> crate::ProviderProblem {
    match error {
        crate::ExternalAuthError::Provider(failure) => {
            assert_eq!(failure.step(), crate::ProviderStep::Discovery);
            failure.problem()
        }
        other => panic!("expected a discovery failure: {other:?}"),
    }
}

/// The test product's client builder.
pub(crate) fn http_builder() -> aster_forge_http::HttpClientBuilder {
    aster_forge_http::HttpClient::builder()
}

/// Serves one connection with `response` (written after the request headers arrive) and
/// returns the server's base URL.
#[cfg(any(feature = "oidc", feature = "qq"))]
pub(super) async fn serve_once(response: impl Into<Vec<u8>>) -> String {
    use tokio::io::AsyncWriteExt;
    let response = response.into();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4096];
        let _ = socket.read(&mut bytes).await.unwrap();
        socket.write_all(&response).await.unwrap();
    });
    url
}

/// A discovery response declaring a body far over the driver's read limit.
#[cfg(feature = "oidc")]
pub(super) const OVERSIZED_RESPONSE: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4194304\r\nConnection: close\r\n\r\n{";

/// A discovery response whose body ends before its declared length.
#[cfg(feature = "oidc")]
pub(super) const INTERRUPTED_RESPONSE: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{\"issuer\"";
