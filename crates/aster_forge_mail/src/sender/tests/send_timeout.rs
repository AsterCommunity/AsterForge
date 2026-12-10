//! The send timeout is validated once, at construction, and every sender reports its own: the
//! outbox dispatcher reads it from the sender (#239).

use std::time::Duration;

use crate::testing::MemoryMailSender;
use crate::{MailSendTimeout, MailSendTimeoutError, MailSender, SmtpMailSender, smtp_sender};

/// Zero and anything past the maximum are refused at construction; both limits are accepted.
#[test]
fn the_send_timeout_is_bounded_at_construction() {
    assert_eq!(
        MailSendTimeout::new(Duration::ZERO),
        Err(MailSendTimeoutError::Zero)
    );
    assert_eq!(
        MailSendTimeout::new(MailSendTimeout::MAX.get() + Duration::from_nanos(1)),
        Err(MailSendTimeoutError::TooLong { max_secs: 3600 })
    );
    for accepted in [Duration::from_nanos(1), Duration::from_hours(1)] {
        assert_eq!(
            MailSendTimeout::new(accepted).expect("accepted").get(),
            accepted
        );
    }
    assert_eq!(MailSendTimeout::MAX.get(), Duration::from_hours(1));
    assert_eq!(MailSendTimeout::DEFAULT.get(), Duration::from_secs(15));
    assert_eq!(
        MailSendTimeoutError::Zero.to_string(),
        "the mail send timeout must be greater than zero"
    );
    assert_eq!(
        MailSendTimeoutError::TooLong { max_secs: 3600 }.to_string(),
        "the mail send timeout must be at most 3600 seconds"
    );
}

/// The SMTP sender reports the timeout it was built with, the memory sender the default.
#[test]
fn every_sender_reports_its_send_timeout() {
    let timeout = MailSendTimeout::new(Duration::from_secs(42)).expect("a valid timeout");
    let settings = || crate::MailRuntimeSettings {
        smtp_host: "smtp.example.com".to_owned(),
        smtp_port: crate::DEFAULT_MAIL_SMTP_PORT,
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "ops@example.com".to_owned(),
        from_name: String::new(),
        encryption_enabled: crate::DEFAULT_MAIL_SECURITY,
    };
    assert_eq!(
        SmtpMailSender::new(settings, timeout).send_timeout(),
        timeout
    );
    assert_eq!(smtp_sender(settings, timeout).send_timeout(), timeout);
    assert_eq!(
        MemoryMailSender::default().send_timeout(),
        MailSendTimeout::DEFAULT
    );
}
