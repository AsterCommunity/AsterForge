//! A `rediss://` client completes a TLS handshake and a command under each rustls feature, with
//! no provider installed by anyone (RFC 0003 rule 5).
//!
//! redis-rs builds its TLS configuration with `rustls::ClientConfig::builder()`, which uses the
//! process default provider. Nothing in Forge installs one: rustls derives it from its features,
//! because `aster_forge_tls` guarantees that exactly one provider is compiled in. Before the
//! first connection there is no default; after it there is. This is the only test in its binary,
//! so no other test can derive the default first.
#![cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]

use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

/// A rustls server for `localhost` that names the build's provider (so it installs nothing) and
/// answers RESP commands: `PONG` to `PING`, `OK` to anything else. Returns its port, the
/// certificate as PEM, and the commands it received.
async fn server() -> (u16, Vec<u8>, JoinHandle<Vec<String>>) {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("certificate");
    #[cfg(feature = "rustls-ring")]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    #[cfg(feature = "rustls-aws-lc-rs")]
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
    let commands = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut stream = BufReader::new(acceptor.accept(stream).await.expect("TLS handshake"));
        let mut commands = Vec::new();
        while let Some(command) = read_command(&mut stream).await {
            let reply: &[u8] = if command.eq_ignore_ascii_case("PING") {
                b"+PONG\r\n"
            } else {
                b"+OK\r\n"
            };
            stream.write_all(reply).await.expect("reply");
            stream.flush().await.expect("flush");
            commands.push(command);
        }
        commands
    });
    (port, certified.cert.pem().into_bytes(), commands)
}

/// Reads one RESP command (an array of bulk strings) and returns its words joined by spaces, or
/// `None` once the client closed the connection.
async fn read_command<S>(stream: &mut BufReader<S>) -> Option<String>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut line = String::new();
    if stream.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
    let mut words = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        stream.read_line(&mut line).await.ok()?;
        let length: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
        let mut word = vec![0; length + 2];
        stream.read_exact(&mut word).await.ok()?;
        word.truncate(length);
        words.push(String::from_utf8(word).ok()?);
    }
    Some(words.join(" "))
}

#[tokio::test]
async fn a_rediss_client_handshakes_without_an_installed_provider() {
    assert!(
        CryptoProvider::get_default().is_none(),
        "nothing installs a rustls provider"
    );
    let (port, root_cert, commands) = server().await;
    let client = aster_forge_redis::redis::Client::build_with_tls(
        format!("rediss://localhost:{port}/"),
        aster_forge_redis::redis::TlsCertificates {
            client_tls: None,
            root_cert: Some(root_cert),
        },
    )
    .expect("client");
    let mut connection = client
        .get_multiplexed_async_connection()
        .await
        .expect("TLS handshake with the process default provider");
    let pong: String = aster_forge_redis::redis::cmd("PING")
        .query_async(&mut connection)
        .await
        .expect("PING");
    assert_eq!(pong, "PONG");
    assert!(
        CryptoProvider::get_default().is_some(),
        "rustls derived its process default from the single compiled-in provider"
    );
    drop(connection);
    drop(client);
    // Dropping the last handle closes the connection, which ends the server's loop.
    let commands = tokio::time::timeout(std::time::Duration::from_secs(10), commands)
        .await
        .expect("the client closed the connection")
        .expect("server");
    assert!(
        commands.iter().any(|command| command == "PING"),
        "{commands:?}"
    );
}
