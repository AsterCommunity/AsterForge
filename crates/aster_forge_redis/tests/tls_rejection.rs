//! A `rediss://` connection that rustls refuses is a configuration error, not an outage (#388):
//! an untrusted certificate and a plaintext server both fail the first connection with a
//! `RedisDriverError` that is not `is_unavailable`, while a refused port is. Products fall back
//! (cache `FallbackToMemory`) only on unavailability, so a bad certificate must not look like a
//! Redis outage.
#![cfg_attr(
    feature = "rustls-aws-lc-rs",
    expect(
        clippy::let_underscore_must_use,
        reason = "test code: a panic fails the test"
    )
)]
#![cfg(feature = "rustls-aws-lc-rs")]

use std::sync::Arc;
use std::time::Duration;

use aster_forge_redis::RedisConnectionPolicy;
use aster_forge_utils::url::CredentialedUrl;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

const POLICY: RedisConnectionPolicy = RedisConnectionPolicy {
    response_timeout: Duration::from_secs(2),
    connection_timeout: Duration::from_secs(2),
    reconnect_min_delay: Duration::from_millis(10),
    reconnect_max_delay: Duration::from_millis(10),
    reconnect_retries: 0,
};

/// The first connection's driver error for `url`.
async fn first_connection_error(url: String) -> aster_forge_redis::RedisDriverError {
    let client =
        aster_forge_redis::client(&CredentialedUrl::Url(url), "redis.endpoint").expect("client");
    // The manager connects on its first command, whose error is the connection's.
    let mut manager = aster_forge_redis::connection_manager(client, POLICY).expect("lazy manager");
    match redis::cmd("PING").query_async::<String>(&mut manager).await {
        Ok(_) => panic!("the connection must fail"),
        Err(error) => error.into(),
    }
}

/// A TLS server for `localhost` whose self-signed certificate the client does not trust.
async fn untrusted_server() -> u16 {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("certificate");
    let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certified.cert.der().to_vec())],
            PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()).into(),
        )
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // The client aborts the handshake; the server's side of it fails too.
                let _ = acceptor.accept(stream).await;
            });
        }
    });
    port
}

/// A plaintext server that answers a TLS `ClientHello` as Redis does: a protocol error line.
async fn plaintext_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut hello = [0; 512];
                let _ = stream.read(&mut hello).await;
                let _ = stream
                    .write_all(b"-ERR Protocol error: invalid multibulk length\r\n")
                    .await;
                let _ = stream.flush().await;
            });
        }
    });
    port
}

#[tokio::test]
async fn an_untrusted_certificate_is_not_unavailability() {
    let port = untrusted_server().await;
    let error = first_connection_error(format!("rediss://localhost:{port}/")).await;
    assert!(!error.is_unavailable(), "{error:?}");
}

#[tokio::test]
async fn a_plaintext_server_behind_rediss_is_not_unavailability() {
    let port = plaintext_server().await;
    let error = first_connection_error(format!("rediss://localhost:{port}/")).await;
    assert!(!error.is_unavailable(), "{error:?}");
}

#[tokio::test]
async fn a_refused_rediss_port_is_unavailability() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve a port");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let error = first_connection_error(format!("rediss://localhost:{port}/")).await;
    assert!(error.is_unavailable(), "{error:?}");
}
