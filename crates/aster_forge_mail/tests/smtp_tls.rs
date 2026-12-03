//! The SMTP TLS backend choice (#166, #163) in each feature combination the crate's test sets
//! build: no backend (`tls-none`), one (`generic` with rustls, `tls-native`) and both
//! (`tls-both`). Every combination runs the same scenarios: building with and without an explicit
//! choice, plaintext delivery to a local SMTP peer, and settings that require TLS. The resolved
//! backend is read through `SmtpMailSender::tls_backend`, never through lettre.
//!
//! These deliver through `SmtpMailSender::send`, so they run in their own binary: the strict log
//! assertions of the sender's unit tests capture the same callsites.

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use aster_forge_mail::{
    MailDeliveryError, MailMessage, MailRecipient, MailRuntimeSettings, MailSender, SmtpMailSender,
    SmtpMailSenderBuildError,
};
use aster_forge_utils::tls::TlsBackend;

/// Every backend this build compiles in.
const COMPILED: &[TlsBackend] = &[
    #[cfg(feature = "rustls")]
    TlsBackend::Rustls,
    #[cfg(feature = "native-tls")]
    TlsBackend::Native,
];

/// A sender for tests that don't exercise the choice: the first compiled backend, chosen
/// explicitly (required when both are compiled in).
fn sender<F>(settings_provider: F) -> SmtpMailSender<F>
where
    F: Fn() -> MailRuntimeSettings + Send + Sync + 'static,
{
    let builder = SmtpMailSender::builder(settings_provider);
    match COMPILED.first() {
        Some(&backend) => builder.tls_backend(backend),
        None => builder,
    }
    .build()
    .expect("a sender with a backend chosen")
}

fn settings(port: u16, encryption_enabled: bool) -> impl Fn() -> MailRuntimeSettings {
    move || MailRuntimeSettings {
        smtp_host: "127.0.0.1".to_owned(),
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
    }
}

/// A local SMTP peer for one connection: it accepts mail in plaintext, advertises STARTTLS when
/// asked to, and answers `STARTTLS` with `220` and then closes (it speaks no TLS). Returns its
/// port and the commands it received.
async fn peer(advertise_starttls: bool) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    let transcript = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut commands = Vec::new();
        write.write_all(b"220 peer ESMTP\r\n").await.expect("greet");
        while let Ok(Some(line)) = lines.next_line().await {
            let command = line.to_ascii_uppercase();
            commands.push(command.clone());
            let reply: &[u8] = if command.starts_with("EHLO") {
                if advertise_starttls {
                    b"250-peer\r\n250 STARTTLS\r\n"
                } else {
                    b"250 peer\r\n"
                }
            } else if command == "STARTTLS" {
                write.write_all(b"220 go ahead\r\n").await.expect("reply");
                break;
            } else if command == "DATA" {
                write.write_all(b"354 send it\r\n").await.expect("reply");
                while let Ok(Some(body)) = lines.next_line().await {
                    if body == "." {
                        break;
                    }
                }
                b"250 queued\r\n"
            } else if command == "QUIT" {
                write.write_all(b"221 bye\r\n").await.expect("reply");
                break;
            } else {
                b"250 ok\r\n"
            };
            write.write_all(reply).await.expect("reply");
        }
        commands
    });
    (port, transcript)
}

/// Without a choice, the only compiled backend is used, no backend leaves `None`, and two
/// backends are refused with an error naming both calls.
#[test]
fn without_a_choice_one_backend_resolves_and_two_are_refused() {
    let built = SmtpMailSender::builder(settings(25, true)).build();
    match COMPILED {
        [] => assert_eq!(built.expect("no backend").tls_backend(), None),
        [only] => assert_eq!(built.expect("one backend").tls_backend(), Some(*only)),
        _ => {
            let error = built.err().expect("two backends need a choice");
            assert_eq!(error, SmtpMailSenderBuildError::TlsBackendNotChosen);
            let text = error.to_string();
            for call in [
                "tls_backend(TlsBackend::Rustls)",
                "tls_backend(TlsBackend::Native)",
            ] {
                assert!(text.contains(call), "{text}");
            }
        }
    }
}

/// A choice this build did not compile is refused when the sender is built, naming the backend
/// and its feature; it is never replaced by the compiled one.
#[test]
fn a_backend_this_build_lacks_is_refused_at_build() {
    let missing: Vec<TlsBackend> = [TlsBackend::Rustls, TlsBackend::Native]
        .into_iter()
        .filter(|backend| !COMPILED.contains(backend))
        .collect();
    assert_eq!(missing.len(), 2 - COMPILED.len());
    for backend in missing {
        let error = SmtpMailSender::builder(settings(25, true))
            .tls_backend(backend)
            .build()
            .err()
            .expect("a backend this build lacks");
        assert_eq!(
            error,
            SmtpMailSenderBuildError::TlsBackendNotCompiled { backend }
        );
        assert!(
            error
                .to_string()
                .contains(&format!("`{}`", backend.feature())),
            "{error}"
        );
    }
}

/// An explicit choice is used as given, whatever else is compiled in.
#[test]
fn each_explicit_choice_is_used() {
    for &backend in COMPILED {
        let sender = SmtpMailSender::builder(settings(25, true))
            .tls_backend(backend)
            .build()
            .expect("an explicit choice");
        assert_eq!(sender.tls_backend(), Some(backend));
    }
}

/// Plaintext settings deliver to a local relay in every build, without STARTTLS.
#[tokio::test]
async fn plaintext_settings_deliver_in_every_build() {
    let (port, transcript) = peer(true).await;
    sender(settings(port, false))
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
/// when no backend is compiled in, naming the features to enable.
#[cfg(not(any(feature = "rustls", feature = "native-tls")))]
#[tokio::test]
async fn settings_requiring_tls_fail_before_connecting_without_a_backend() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port();
    for port in [port, 465] {
        let error = sender(settings(port, true))
            .send(message())
            .await
            .expect_err("TLS without a backend");
        assert_eq!(error, MailDeliveryError::TlsBackendNotCompiled);
        let text = error.to_string();
        assert!(
            text.contains("`rustls`") && text.contains("`native-tls`"),
            "{text}"
        );
    }
    assert_eq!(
        listener.accept().map(|_| ()).map_err(|error| error.kind()),
        Err(std::io::ErrorKind::WouldBlock),
        "nothing connected"
    );
}

/// STARTTLS settings upgrade with each compiled backend and never continue in plaintext: the
/// peer sees `STARTTLS` and no `MAIL FROM`.
#[cfg(any(feature = "rustls", feature = "native-tls"))]
#[tokio::test]
async fn starttls_settings_require_tls_with_the_chosen_backend() {
    for &backend in COMPILED {
        let (port, transcript) = peer(true).await;
        let sender = SmtpMailSender::builder(settings(port, true))
            .tls_backend(backend)
            .build()
            .expect("an explicit choice");
        assert_eq!(sender.tls_backend(), Some(backend));
        let error = sender
            .send(message())
            .await
            .expect_err("the peer speaks no TLS");
        assert!(
            matches!(error, MailDeliveryError::Delivery(_)),
            "{backend:?}: {error:?}"
        );
        let commands = transcript.await.expect("peer");
        assert_eq!(
            commands.last().map(String::as_str),
            Some("STARTTLS"),
            "{backend:?}: {commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|command| command.starts_with("MAIL FROM")),
            "{backend:?}: {commands:?}"
        );
    }
}

/// A server that does not offer STARTTLS gets no mail from STARTTLS settings.
#[cfg(any(feature = "rustls", feature = "native-tls"))]
#[tokio::test]
async fn starttls_settings_refuse_a_server_without_starttls() {
    for &backend in COMPILED {
        let (port, transcript) = peer(false).await;
        let error = SmtpMailSender::builder(settings(port, true))
            .tls_backend(backend)
            .build()
            .expect("an explicit choice")
            .send(message())
            .await
            .expect_err("no STARTTLS offered");
        assert!(
            matches!(error, MailDeliveryError::Delivery(_)),
            "{backend:?}: {error:?}"
        );
        let commands = transcript.await.expect("peer");
        assert!(
            !commands
                .iter()
                .any(|command| command.starts_with("MAIL FROM")),
            "{backend:?}: {commands:?}"
        );
    }
}
