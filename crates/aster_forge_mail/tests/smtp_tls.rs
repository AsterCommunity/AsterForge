//! The SMTP TLS backend (#166, #163) in each feature combination the crate's test sets build:
//! rustls with aws-lc-rs (`generic`), rustls with ring (`tls-rustls-ring`), native TLS
//! (`tls-native`) and none (`tls-none`). Plaintext delivers in every build; settings that require
//! TLS fail before connecting without a backend, and never continue in plaintext with one.
//!
//! These deliver through `SmtpMailSender::send`, so they run in their own binary: the strict log
//! assertions of the sender's unit tests capture the same callsites.

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use aster_forge_mail::{
    MailDeliveryError, MailMessage, MailRecipient, MailRuntimeSettings, MailSendTimeout,
    MailSender, SmtpMailSender,
};

fn settings(port: u16, encryption_enabled: bool) -> impl Fn() -> MailRuntimeSettings {
    move || MailRuntimeSettings {
        smtp_host: "localhost".to_owned(),
        smtp_port: port,
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "ops@example.com".to_owned(),
        from_name: String::new(),
        encryption_enabled,
    }
}

fn message() -> MailMessage {
    MailMessage {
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
    }
}

/// What a local SMTP peer does when the client sends `STARTTLS`.
#[derive(Clone, Copy)]
enum OnStartTls {
    /// It doesn't advertise STARTTLS at all.
    #[cfg(any(
        feature = "rustls-aws-lc-rs",
        feature = "rustls-ring",
        feature = "native-tls"
    ))]
    NotOffered,
    /// It answers `220` and closes: it speaks no TLS.
    Close,
    /// It answers `220` and runs a TLS handshake with a self-signed certificate.
    #[cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]
    SelfSigned,
}

/// A local SMTP peer for one connection. Returns its port and the plaintext commands it
/// received.
async fn peer(on_starttls: OnStartTls) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    let transcript = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut stream = BufReader::new(stream);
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
                match on_starttls {
                    #[cfg(any(
                        feature = "rustls-aws-lc-rs",
                        feature = "rustls-ring",
                        feature = "native-tls"
                    ))]
                    OnStartTls::NotOffered => b"250 peer\r\n",
                    OnStartTls::Close => b"250-peer\r\n250 STARTTLS\r\n",
                    #[cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]
                    OnStartTls::SelfSigned => b"250-peer\r\n250 STARTTLS\r\n",
                }
            } else if command == "STARTTLS" {
                stream.write_all(b"220 go ahead\r\n").await.expect("reply");
                #[cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]
                if let OnStartTls::SelfSigned = on_starttls {
                    // The client must refuse the certificate: the handshake fails.
                    let accepted = self_signed_acceptor()
                        .accept(stream.into_inner())
                        .await
                        .is_ok();
                    assert!(!accepted, "the client accepted a self-signed certificate");
                }
                break;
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
    (port, transcript)
}

/// A rustls server with a certificate for `localhost` that no root store trusts. It names the
/// build's provider, so nothing installs one.
#[cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]
fn self_signed_acceptor() -> tokio_rustls::TlsAcceptor {
    use std::sync::Arc;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("certificate");
    #[cfg(feature = "rustls-ring")]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    #[cfg(feature = "rustls-aws-lc-rs")]
    let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.cert.der().to_vec())],
            PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .expect("server config");
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

/// Plaintext settings deliver to a local relay in every build, without STARTTLS.
#[tokio::test]
async fn plaintext_settings_deliver_in_every_build() {
    let (port, transcript) = peer(OnStartTls::Close).await;
    SmtpMailSender::new(settings(port, false), MailSendTimeout::DEFAULT)
        .send(message())
        .await
        .expect("plaintext delivery");
    let commands = transcript.await.expect("peer");
    assert!(commands[0].starts_with("EHLO"), "{commands:?}");
    assert!(
        commands
            .iter()
            .any(|command| command.starts_with("MAIL FROM")),
        "{commands:?}"
    );
    assert!(
        !commands.iter().any(|command| command == "STARTTLS"),
        "{commands:?}"
    );
}

/// Settings that require TLS (STARTTLS, and implicit TLS on port 465) fail before any connection
/// when no backend is compiled in, with the shared error naming the features to enable.
#[cfg(not(any(
    feature = "rustls-aws-lc-rs",
    feature = "rustls-ring",
    feature = "native-tls"
)))]
#[tokio::test]
async fn settings_requiring_tls_fail_before_connecting_without_a_backend() {
    use std::error::Error as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port();
    for port in [port, 465] {
        let error = SmtpMailSender::new(settings(port, true), MailSendTimeout::DEFAULT)
            .send(message())
            .await
            .expect_err("TLS without a backend");
        assert!(
            matches!(
                error,
                MailDeliveryError::Tls(aster_forge_tls::TlsNotCompiled {
                    krate: "aster_forge_mail",
                    what: "SMTP encryption (`encryption_enabled`)",
                })
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the SMTP settings require TLS, which this build lacks"
        );
        let source = error.source().expect("the shared error").to_string();
        for feature in ["`rustls-aws-lc-rs`", "`rustls-ring`", "`native-tls`"] {
            assert!(source.contains(feature), "{source}");
        }
    }
    assert_eq!(
        listener.accept().map(|_| ()).map_err(|error| error.kind()),
        Err(std::io::ErrorKind::WouldBlock),
        "nothing connected"
    );
}

/// STARTTLS settings upgrade with the compiled backend and never continue in plaintext: the peer
/// sees `STARTTLS` and no `MAIL FROM`.
#[cfg(any(
    feature = "rustls-aws-lc-rs",
    feature = "rustls-ring",
    feature = "native-tls"
))]
#[tokio::test]
async fn starttls_settings_never_fall_back_to_plaintext() {
    let (port, transcript) = peer(OnStartTls::Close).await;
    let error = SmtpMailSender::new(settings(port, true), MailSendTimeout::DEFAULT)
        .send(message())
        .await
        .expect_err("the peer speaks no TLS");
    assert!(
        matches!(error, MailDeliveryError::Smtp(_)) && !error.is_permanent(),
        "{error:?}"
    );
    let commands = transcript.await.expect("peer");
    assert_eq!(
        commands.last().map(String::as_str),
        Some("STARTTLS"),
        "{commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|command| command.starts_with("MAIL FROM")),
        "{commands:?}"
    );
}

/// A server that does not offer STARTTLS gets no mail from STARTTLS settings.
#[cfg(any(
    feature = "rustls-aws-lc-rs",
    feature = "rustls-ring",
    feature = "native-tls"
))]
#[tokio::test]
async fn starttls_settings_refuse_a_server_without_starttls() {
    let (port, transcript) = peer(OnStartTls::NotOffered).await;
    let error = SmtpMailSender::new(settings(port, true), MailSendTimeout::DEFAULT)
        .send(message())
        .await
        .expect_err("no STARTTLS offered");
    assert!(
        matches!(error, MailDeliveryError::Smtp(_)) && !error.is_permanent(),
        "{error:?}"
    );
    let commands = transcript.await.expect("peer");
    assert!(
        !commands
            .iter()
            .any(|command| command.starts_with("MAIL FROM")),
        "{commands:?}"
    );
}

/// Certificates are verified under rustls: a certificate that the webpki roots don't trust fails
/// the handshake, and no mail goes out. No rustls provider is installed by anyone, and none ends up
/// installed: lettre uses the one its feature selected.
#[cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]
#[tokio::test]
async fn an_untrusted_certificate_fails_the_handshake() {
    use tokio_rustls::rustls::crypto::CryptoProvider;
    assert!(CryptoProvider::get_default().is_none());
    let (port, transcript) = peer(OnStartTls::SelfSigned).await;
    let error = SmtpMailSender::new(settings(port, true), MailSendTimeout::DEFAULT)
        .send(message())
        .await
        .expect_err("an untrusted certificate");
    assert!(
        matches!(error, MailDeliveryError::Smtp(_)) && !error.is_permanent(),
        "{error:?}"
    );
    let commands = transcript.await.expect("peer");
    assert_eq!(commands.last().map(String::as_str), Some("STARTTLS"));
    assert!(CryptoProvider::get_default().is_none());
}
