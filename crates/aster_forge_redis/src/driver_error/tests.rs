use std::error::Error as _;

use redis::{ErrorKind, ServerErrorKind};

use super::RedisDriverError;

fn error(kind: ErrorKind) -> RedisDriverError {
    redis::RedisError::from((kind, "fake error")).into()
}

#[test]
fn unavailability_is_io_lost_cluster_connections_and_transient_server_states() {
    for kind in [
        ErrorKind::Io,
        ErrorKind::ClusterConnectionNotFound,
        ErrorKind::Server(ServerErrorKind::BusyLoading),
        ErrorKind::Server(ServerErrorKind::TryAgain),
        ErrorKind::Server(ServerErrorKind::ClusterDown),
        ErrorKind::Server(ServerErrorKind::MasterDown),
        ErrorKind::Server(ServerErrorKind::ReadOnly),
    ] {
        assert!(
            error(kind).is_unavailable(),
            "{kind:?} should indicate unavailability"
        );
    }
    let io: RedisDriverError =
        redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)).into();
    assert!(io.is_unavailable());
}

#[test]
fn deterministic_errors_are_not_unavailability() {
    for kind in [
        ErrorKind::Server(ServerErrorKind::ResponseError),
        ErrorKind::Server(ServerErrorKind::ExecAbort),
        ErrorKind::Server(ServerErrorKind::NoScript),
        ErrorKind::Server(ServerErrorKind::Moved),
        ErrorKind::Server(ServerErrorKind::Ask),
        ErrorKind::Server(ServerErrorKind::CrossSlot),
        ErrorKind::Server(ServerErrorKind::NotBusy),
        ErrorKind::Server(ServerErrorKind::NoSub),
        ErrorKind::Server(ServerErrorKind::NoPerm),
        ErrorKind::AuthenticationFailed,
        ErrorKind::InvalidClientConfig,
        ErrorKind::UnexpectedReturnType,
        ErrorKind::Client,
        ErrorKind::Extension,
        ErrorKind::RESP3NotSupported,
        ErrorKind::Parse,
    ] {
        assert!(
            !error(kind).is_unavailable(),
            "{kind:?} should not indicate unavailability"
        );
    }
    let wrong_type: RedisDriverError =
        redis::make_extension_error("WRONGTYPE".into(), Some("wrong kind of value".into())).into();
    assert!(!wrong_type.is_unavailable());
}

/// redis-rs echoes a rejected URL query value; the wrapper shows only the kind.
#[test]
fn display_and_debug_never_show_url_text() {
    let url = "redis://app:hunter2@cache.example:6379/0?protocol=hunter2";
    let raw = redis::Client::open(url).expect_err("an invalid protocol version");
    assert!(
        raw.to_string().contains("hunter2"),
        "the premise: redis-rs quotes the URL value ({raw})"
    );
    let error = RedisDriverError::from(raw);
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(
            !text.contains("hunter2") && !text.contains("cache.example"),
            "{text}"
        );
    }
    assert_eq!(
        error.to_string(),
        "redis driver error (kind InvalidClientConfig)"
    );
    assert_eq!(error.kind(), ErrorKind::InvalidClientConfig);
    assert!(error.redis_error().to_string().contains("hunter2"));
}

/// Server replies quote command arguments; only the code word is shown.
#[test]
fn server_errors_show_the_code_but_not_the_reply() {
    let error = RedisDriverError::from(redis::make_extension_error(
        "WRONGTYPE".into(),
        Some("Operation against key user:alice@example.com".into()),
    ));
    assert_eq!(
        error.to_string(),
        "redis driver error (kind Extension, code WRONGTYPE)"
    );
    assert_eq!(
        format!("{error:?}"),
        r#"RedisDriverError { kind: Extension, code: Some("WRONGTYPE") }"#
    );

    let response = error_with_detail(ErrorKind::Server(ServerErrorKind::NoPerm));
    assert_eq!(
        response.to_string(),
        "redis driver error (kind Server(NoPerm), code NOPERM)"
    );

    for code in ["alice@example.com", "lower", "", &"X".repeat(33)] {
        let error = RedisDriverError::from(redis::make_extension_error(code.to_owned(), None));
        assert_eq!(
            error.to_string(),
            "redis driver error (kind Extension)",
            "{code:?} is not a code word"
        );
    }
}

fn error_with_detail(kind: ErrorKind) -> RedisDriverError {
    redis::RedisError::from((kind, "fake error", "user:alice@example.com".to_owned())).into()
}

#[test]
fn it_ends_the_chain() {
    let error = RedisDriverError::from(redis::RedisError::from(std::io::Error::other(
        "connect to cache.example:6379",
    )));
    assert!(error.source().is_none());
    assert!(!format!("{error} {error:?}").contains("cache.example"));
}

/// rustls's handshake failures and a host name that is no DNS name arrive as I/O errors, but
/// they are TLS rejections, not unavailability: waiting cannot fix a certificate (#388). A plain
/// I/O error, even one of the same `io::ErrorKind`, still is unavailability.
#[cfg(feature = "rustls-aws-lc-rs")]
#[test]
fn tls_rejections_are_not_unavailability() {
    let handshake = |error: rustls::Error| -> RedisDriverError {
        redis::RedisError::from(std::io::Error::new(std::io::ErrorKind::InvalidData, error)).into()
    };
    for rejection in [
        rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName),
        rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType),
        rustls::Error::AlertReceived(rustls::AlertDescription::HandshakeFailure),
    ] {
        let error = handshake(rejection);
        assert_eq!(error.kind(), ErrorKind::Io);
        assert!(!error.is_unavailable(), "{error:?}");
    }
    let name =
        rustls::pki_types::ServerName::try_from("not a host name!").expect_err("not a DNS name");
    let name: RedisDriverError = redis::RedisError::from(name).into();
    assert_eq!(name.kind(), ErrorKind::Io);
    assert!(!name.is_unavailable());

    let plain: RedisDriverError = redis::RedisError::from(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "not TLS",
    ))
    .into();
    assert!(plain.is_unavailable());
    let eof: RedisDriverError = redis::RedisError::from(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "tls handshake eof",
    ))
    .into();
    assert!(eof.is_unavailable());
}
