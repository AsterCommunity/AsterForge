//! A rustls client builds and completes a TLS handshake with no rustls provider installed by
//! anyone, the way a product runs (RFC 0003 rule 5): the provider comes from the build's features.
//! Its own test binary, with one test, so no other test has touched rustls's process default.
#![cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]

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

    // Under `rustls-ring` this panicked in reqwest before `aster_forge_http` let rustls derive
    // its default (reqwest-0.13.5 `client.rs:2499`).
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
    #[cfg(feature = "rustls-ring")]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    #[cfg(not(feature = "rustls-ring"))]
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

    // Under ring the default in effect is the one rustls derived from its features at the
    // client's construction; nobody installed one. Under aws-lc-rs reqwest needs no default, and
    // none exists.
    #[cfg(feature = "rustls-ring")]
    assert_eq!(
        format!(
            "{:?}",
            CryptoProvider::get_default()
                .expect("derived from rustls's features")
                .key_provider
        ),
        format!(
            "{:?}",
            tokio_rustls::rustls::crypto::ring::default_provider().key_provider
        )
    );
    #[cfg(not(feature = "rustls-ring"))]
    assert!(CryptoProvider::get_default().is_none());
}
