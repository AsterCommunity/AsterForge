//! Real lettre errors from a scripted SMTP peer: each is classified by its reply code or
//! lettre's flags, and `Display` and `Debug` show only the kind and the code, never the
//! server's text or the recipient (#307).

use std::error::Error as _;

use crate::test_smtp::{
    RECIPIENT, REPLY_TEXT, TIMEOUT, closed_port, message, refusing_peer, settings,
};
use crate::{
    MailDeliveryError, MailSendTimeout, MailSender, SmtpFailure, SmtpFailureKind, SmtpMailSender,
};

async fn send_through(port: u16) -> MailDeliveryError {
    let sender = SmtpMailSender::new(move || settings(port), MailSendTimeout::DEFAULT);
    tokio::time::timeout(TIMEOUT, sender.send(message()))
        .await
        .expect("the scripted exchange ends")
        .expect_err("the peer refuses")
}

/// Neither rendering of `error` carries the server's text or the recipient, and the error
/// chain ends at the failure: lettre's error is not reachable through `source()`.
fn assert_redacted(error: &MailDeliveryError) {
    for text in [
        error.to_string(),
        format!("{error:?}"),
        format!("{error:#?}"),
    ] {
        for secret in [REPLY_TEXT, "SERVER-SAYS", RECIPIENT] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }
    assert!(error.source().is_none(), "{error:?}");
}

#[tokio::test]
async fn refusals_are_classified_by_their_reply_code() {
    for (command, code, kind, permanent, text) in [
        (
            "RCPT",
            550,
            SmtpFailureKind::Permanent,
            true,
            "the SMTP server refused the mail permanently (reply 550)",
        ),
        (
            "DATA",
            554,
            SmtpFailureKind::Permanent,
            true,
            "the SMTP server refused the mail permanently (reply 554)",
        ),
        (
            "RCPT",
            450,
            SmtpFailureKind::Transient,
            false,
            "the SMTP server refused the mail temporarily (reply 450)",
        ),
        (
            "MAIL",
            421,
            SmtpFailureKind::Transient,
            false,
            "the SMTP server refused the mail temporarily (reply 421)",
        ),
        (
            "MAIL",
            530,
            SmtpFailureKind::Authentication,
            false,
            "the SMTP server refused the login (reply 530)",
        ),
    ] {
        let error = send_through(refusing_peer(command, code).await).await;
        let MailDeliveryError::Smtp(failure) = &error else {
            panic!("{command} {code}: {error:?}");
        };
        assert_eq!(failure.kind(), kind, "{command} {code}");
        assert_eq!(failure.reply_code(), Some(code));
        assert_eq!(error.is_permanent(), permanent, "{command} {code}");
        assert_eq!(error.to_string(), text);
        assert_eq!(
            format!("{error:?}"),
            format!("Smtp(SmtpFailure {{ kind: {kind:?}, reply_code: Some({code}), .. }})")
        );
        assert_redacted(&error);
        // The raw error keeps the server's text for the accessor documented "never log".
        assert!(
            failure
                .raw()
                .expect("a server's refusal")
                .to_string()
                .contains(REPLY_TEXT),
            "{command} {code}"
        );
    }
}

/// `SmtpFailure::refused` (test support) is the failure a server's refusal with the same code
/// is, in all a caller observes but `raw()`: the kind, the reply code, `Display`, `Debug`,
/// `is_permanent` and the `error_kind` log field. Every refusal class is covered (4yz, 5yz, the
/// login replies) with both ends of each digit's range; codes that are not refusals are refused.
#[tokio::test]
async fn a_test_refusal_is_classified_like_a_servers() {
    for code in [
        400, 421, 450, 451, 452, 454, 459, 500, 501, 530, 531, 534, 535, 538, 550, 551, 552, 553,
        554, 555, 559,
    ] {
        let real = send_through(refusing_peer("RCPT", code).await).await;
        let MailDeliveryError::Smtp(real_failure) = &real else {
            panic!("{code}: {real:?}");
        };
        let built = SmtpFailure::refused(code).expect("a refusal");
        assert_eq!(built.kind(), real_failure.kind(), "{code}");
        assert_eq!(built.reply_code(), Some(code));
        assert!(built.raw().is_none(), "{code}");
        let built = MailDeliveryError::Smtp(built);
        assert_eq!(built.to_string(), real.to_string(), "{code}");
        assert_eq!(format!("{built:?}"), format!("{real:?}"), "{code}");
        assert_eq!(built.is_permanent(), real.is_permanent(), "{code}");
        assert_eq!(built.error_kind(), real.error_kind(), "{code}");
        assert_redacted(&built);
    }
    for code in [
        0,
        1,
        99,
        200,
        250,
        354,
        399,
        460,
        469,
        560,
        599,
        600,
        999,
        4500,
        u16::MAX,
    ] {
        assert!(SmtpFailure::refused(code).is_none(), "{code}");
    }
}

#[tokio::test]
async fn a_refused_connection_is_a_connection_failure() {
    let error = send_through(closed_port().await).await;
    let MailDeliveryError::Smtp(failure) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(failure.kind(), SmtpFailureKind::Connection);
    assert_eq!(failure.reply_code(), None);
    assert!(!error.is_permanent());
    assert_eq!(error.to_string(), "the SMTP connection failed");
    assert_redacted(&error);
}

#[tokio::test]
async fn an_unparsable_recipient_is_permanent_and_never_echoed() {
    let sender = SmtpMailSender::new(move || settings(1), MailSendTimeout::DEFAULT);
    let mut message = message();
    message.to.address = "victim-at-example.net".to_owned();
    let error = sender
        .send(message)
        .await
        .expect_err("an invalid recipient");
    assert!(error.is_permanent(), "{error:?}");
    assert_eq!(error.to_string(), "the mail recipient address is invalid");
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains("victim"), "{text}");
    }
}
