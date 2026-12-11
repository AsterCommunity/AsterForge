//! The one SMTP classification, against reply codes built with lettre's own `Code`, and the
//! fixed `Display` of every delivery error.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use lettre::transport::smtp::response::{Category, Code, Detail, Severity};

use super::{
    MailAddressParseError, MailAddressRole, MailDeliveryError, MailMessageBuildError,
    MailSettingsProblem, Signal, SmtpFailureKind, kind_of,
};
use crate::MailSendTimeout;

fn code(severity: Severity, category: Category, detail: Detail) -> Code {
    Code::new(severity, category, detail)
}

#[test]
fn a_reply_code_decides_the_kind_whatever_the_flags() {
    use Category::{Connections, Information, MailSystem, Syntax, Unspecified3, Unspecified4};
    use Detail::{Eight, Five, Four, One, Two, Zero};
    use Severity::{PermanentNegativeCompletion as P, TransientNegativeCompletion as T};
    let cases = [
        // 5yz: the server will not accept this mail.
        (code(P, MailSystem, Zero), SmtpFailureKind::Permanent), // 550
        (code(P, MailSystem, One), SmtpFailureKind::Permanent),  // 551
        (code(P, MailSystem, Two), SmtpFailureKind::Permanent),  // 552
        (code(P, MailSystem, Four), SmtpFailureKind::Permanent), // 554
        (code(P, Syntax, Zero), SmtpFailureKind::Permanent),     // 500
        (code(P, Unspecified3, One), SmtpFailureKind::Permanent), // 531
        // RFC 4954: the login, which the settings decide.
        (code(P, Unspecified3, Zero), SmtpFailureKind::Authentication), // 530
        (code(P, Unspecified3, Four), SmtpFailureKind::Authentication), // 534
        (code(P, Unspecified3, Five), SmtpFailureKind::Authentication), // 535
        (
            code(P, Unspecified3, Eight),
            SmtpFailureKind::Authentication,
        ), // 538
        // 4yz, a temporary authentication failure (454) included.
        (code(T, MailSystem, Zero), SmtpFailureKind::Transient), // 450
        (code(T, Connections, One), SmtpFailureKind::Transient), // 421
        (code(T, MailSystem, One), SmtpFailureKind::Transient),  // 451
        (code(T, Unspecified4, Four), SmtpFailureKind::Transient), // 444
        (code(T, MailSystem, Four), SmtpFailureKind::Transient), // 454
        // A positive code is never an error lettre builds; if it were, it is a protocol fault.
        (
            code(Severity::PositiveCompletion, Information, Zero),
            SmtpFailureKind::Protocol,
        ),
    ];
    for (status, kind) in cases {
        for signal in [
            Signal::Timeout,
            Signal::Tls,
            Signal::Protocol,
            Signal::Connection,
        ] {
            assert_eq!(kind_of(Some(status), signal), kind, "{status:?} {signal:?}");
        }
    }
}

#[test]
fn without_a_reply_code_lettres_flags_decide() {
    for (signal, kind) in [
        (Signal::Timeout, SmtpFailureKind::Timeout),
        (Signal::Tls, SmtpFailureKind::Tls),
        (Signal::Protocol, SmtpFailureKind::Protocol),
        (Signal::Connection, SmtpFailureKind::Connection),
    ] {
        assert_eq!(kind_of(None, signal), kind);
    }
}

#[test]
fn only_a_refused_mail_or_recipient_is_permanent() {
    let timeout = MailSendTimeout::DEFAULT;
    let address = MailAddressParseError::new(
        "not an address"
            .parse::<lettre::Address>()
            .expect_err("an invalid address"),
    );
    let recipient = MailDeliveryError::InvalidAddress {
        role: MailAddressRole::Recipient,
        source: address.clone(),
    };
    assert!(recipient.is_permanent());
    for error in [
        MailDeliveryError::NotConfigured(MailSettingsProblem::Missing),
        MailDeliveryError::NotConfigured(MailSettingsProblem::PartialCredentials),
        MailDeliveryError::InvalidAddress {
            role: MailAddressRole::Sender,
            source: address,
        },
        MailDeliveryError::TimedOut { timeout },
        MailDeliveryError::ClaimEnded,
        MailDeliveryError::NotSent,
    ] {
        assert!(!error.is_permanent(), "{error:?}");
    }
}

#[test]
fn display_is_fixed_text() {
    let address = MailAddressParseError::new(
        "not an address"
            .parse::<lettre::Address>()
            .expect_err("an invalid address"),
    );
    for (error, text) in [
        (
            MailDeliveryError::NotConfigured(MailSettingsProblem::Missing),
            "the mail settings are not ready: the SMTP host or the sender address is not set",
        ),
        (
            MailDeliveryError::NotConfigured(MailSettingsProblem::PartialCredentials),
            "the mail settings are not ready: the SMTP username and password must both be set \
             or both be empty",
        ),
        (
            MailDeliveryError::InvalidAddress {
                role: MailAddressRole::Recipient,
                source: address,
            },
            "the mail recipient address is invalid",
        ),
        (
            MailDeliveryError::TimedOut {
                timeout: MailSendTimeout::new(std::time::Duration::from_millis(1_500))
                    .expect("a timeout"),
            },
            "mail delivery timed out after 1500 ms",
        ),
        (
            MailDeliveryError::NotSent,
            "mail outbox delivery returned without sending the mail",
        ),
    ] {
        assert_eq!(error.to_string(), text);
    }
}

/// The mail library's reason stays in the source chain under Forge's fixed text, so a logged
/// chain keeps it, while the variants expose no type of that library.
#[test]
fn the_libraries_reason_is_the_last_link_of_the_chain() {
    use std::error::Error as _;

    let chain = |error: &MailDeliveryError| {
        let mut links = vec![error.to_string()];
        let mut source = error.source();
        while let Some(link) = source {
            links.push(link.to_string());
            source = link.source();
        }
        links
    };
    let address = MailDeliveryError::InvalidAddress {
        role: MailAddressRole::Recipient,
        source: MailAddressParseError::new(
            "victim-at-example.net"
                .parse::<lettre::Address>()
                .expect_err("an invalid address"),
        ),
    };
    let links = chain(&address);
    assert_eq!(
        links[..2],
        [
            "the mail recipient address is invalid",
            "the address does not parse",
        ]
    );
    assert_eq!(
        links.len(),
        3,
        "the library's reason is the last link: {links:?}"
    );
    let message = MailDeliveryError::Message(MailMessageBuildError::new(
        lettre::error::Error::MissingFrom,
    ));
    let links = chain(&message);
    assert_eq!(
        links[..2],
        [
            "the mail message could not be assembled",
            "the message builder refused the message",
        ]
    );
    assert_eq!(
        links.len(),
        3,
        "the library's reason is the last link: {links:?}"
    );
    for error in [&address, &message] {
        assert!(!format!("{error:?}").contains("victim"), "{error:?}");
    }
}
