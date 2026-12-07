//! A rustls client builds and completes a TLS handshake with no rustls provider installed by
//! anyone, the way a product runs (RFC 0003 rule 5): the provider comes from the build's features.
//! Its own test binary, with one test, so no other test has touched rustls's process default.
#![cfg(feature = "rustls-aws-lc-rs")]

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::{
    ServerConfig,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};

#[tokio::test]
async fn a_client_handshakes_without_an_installed_provider() {
    // Nothing was installed before the client is built: no product call, no test setup.
    assert!(CryptoProvider::get_default().is_none());

    let cert = rcgen::generate_simple_self_signed(vec!["provider.test".into()]).unwrap();
    let root = reqwest::Certificate::from_der(cert.cert.der()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = aster_forge_http::HttpClient::builder()
        .add_root_certificate(root)
        .resolve_to_addrs("provider.test", &[addr])
        .build()
        .unwrap();

    // The server names its provider, so it installs and derives nothing itself.
    let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.cert.der().to_vec())],
            PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(socket).await.unwrap();
        let mut bytes = [0; 1024];
        assert!(tls.read(&mut bytes).await.unwrap() > 0);
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        tls.shutdown().await.unwrap();
    });
    let response = client
        .get(format!("https://provider.test:{}/", addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    server.await.unwrap();

    // reqwest uses aws-lc-rs without a process default, and none exists.
    assert!(CryptoProvider::get_default().is_none());
}
