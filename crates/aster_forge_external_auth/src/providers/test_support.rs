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

/// The test product's client builder: it names a backend when both are compiled in, as every
/// product must. rustls with ring needs an application-installed provider, which these tests
/// don't install, so they name native TLS there.
pub(crate) fn http_builder() -> aster_forge_http::HttpClientBuilder {
    let builder = aster_forge_http::HttpClient::builder();
    #[cfg(all(
        feature = "rustls-aws-lc-rs",
        any(feature = "native-tls", feature = "native-tls-vendored")
    ))]
    let builder = builder.tls_backend(aster_forge_utils::tls::TlsBackend::Rustls);
    #[cfg(all(
        not(feature = "rustls-aws-lc-rs"),
        feature = "rustls-ring",
        any(feature = "native-tls", feature = "native-tls-vendored")
    ))]
    let builder = builder.tls_backend(aster_forge_utils::tls::TlsBackend::Native);
    builder
}

#[cfg(all(
    any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"),
    any(feature = "native-tls", feature = "native-tls-vendored")
))]
#[test]
fn fallback_clients_with_both_tls_backends_compiled_are_a_config_error_naming_the_fix() {
    let provider = crate::registry::tests_for_transport_config();
    let mut errors = Vec::new();
    #[cfg(feature = "oauth2")]
    errors.push(super::oauth2::oauth2_http_client(&provider).err().unwrap());
    #[cfg(feature = "oidc")]
    errors.push(super::oidc::oidc_http_client(&provider).err().unwrap());
    for error in errors {
        assert!(
            matches!(error, crate::ExternalAuthError::Config(_)),
            "{error:?}"
        );
        let message = error.to_string();
        for needle in [
            "rustls",
            "native-tls",
            "outbound_http_client",
            "tls_backend",
        ] {
            assert!(message.contains(needle), "{message}");
        }
    }
}
