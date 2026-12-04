//! A full SMTP exchange over rustls with the crate's own TLS parameters: the build's provider
//! and the webpki root store from lettre, plus the test server's root. Nothing installs a rustls
//! provider (RFC 0003 rule 5).
use std::sync::Arc;

use lettre::transport::smtp::client::{Certificate, Tls};
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

use crate::sender::{build_lettre_message, tls_parameters_builder};
use crate::{MailMessage, MailRecipient};

/// An implicit-TLS SMTP peer for one connection with a certificate for `localhost`. Returns its
/// port, the certificate, and the commands it received over TLS.
async fn tls_peer() -> (u16, Vec<u8>, tokio::task::JoinHandle<Vec<String>>) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("certificate");
    let der = cert.cert.der().to_vec();
    #[cfg(feature = "rustls-ring")]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    #[cfg(feature = "rustls-aws-lc-rs")]
    let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(der.clone())],
            PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    let transcript = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let mut stream = BufReader::new(acceptor.accept(socket).await.expect("TLS handshake"));
        let mut commands = Vec::new();
        stream
            .write_all(b"220 peer ESMTP\r\n")
            .await
            .expect("greet");
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                break;
            }
            let command = line.trim_end().to_ascii_uppercase();
            commands.push(command.clone());
            let reply: &[u8] = if command.starts_with("EHLO") {
                b"250 peer\r\n"
            } else if command == "DATA" {
                stream.write_all(b"354 send it\r\n").await.expect("reply");
                loop {
                    let mut body = String::new();
                    if stream.read_line(&mut body).await.unwrap_or(0) == 0 || body == ".\r\n" {
                        break;
                    }
                }
                b"250 queued\r\n"
            } else if command == "QUIT" {
                stream.write_all(b"221 bye\r\n").await.expect("reply");
                break;
            } else {
                b"250 ok\r\n"
            };
            stream.write_all(reply).await.expect("reply");
        }
        commands
    });
    (port, der, transcript)
}

#[tokio::test]
async fn a_trusted_certificate_completes_the_handshake_and_delivers() {
    let (port, der, transcript) = tls_peer().await;
    let parameters = tls_parameters_builder("localhost")
        .add_root_certificate(Certificate::from_der(der).expect("root"))
        .build_rustls()
        .expect("TLS parameters");
    let transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("localhost")
        .port(port)
        .tls(Tls::Wrapper(parameters))
        .build();
    let message = build_lettre_message(MailMessage {
        from: MailRecipient {
            address: "ops@example.com".to_owned(),
            display_name: None,
        },
        to: MailRecipient {
            address: "user@example.com".to_owned(),
            display_name: None,
        },
        subject: "Subject".to_owned(),
        text_body: "Text".to_owned(),
        html_body: "<p>Text</p>".to_owned(),
        idempotency_key: None,
    })
    .expect("message");
    transport.send(message).await.expect("delivery over TLS");
    let commands = transcript.await.expect("peer");
    assert!(
        commands
            .iter()
            .any(|command| command.starts_with("MAIL FROM")),
        "{commands:?}"
    );
    // lettre used the provider its feature selected; nothing installed one.
    assert!(CryptoProvider::get_default().is_none());
}
