//! Errors of the shared mail senders (#307): typed variants with fixed `Display` text, and the
//! SMTP failure newtype that keeps the server's reply text out of `Display`, `Debug` and
//! `source()`.

use std::fmt;
use std::sync::Arc;

use aster_forge_tls::TlsNotCompiled;
use lettre::address::AddressError;
use lettre::transport::smtp::response::{Category, Code, Detail, Severity};

use super::MailSendTimeout;

/// Error returned by shared mail senders.
///
/// `Display` is fixed text with at most an SMTP reply code or a timeout: never an address, a
/// subject or the server's reply text, so it is safe to log and to store (the outbox stores it
/// as the row's `last_error`). [`Self::is_permanent`] says whether sending the same mail again
/// can succeed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum MailDeliveryError {
    /// The runtime settings cannot send yet. Nothing was sent.
    #[error("the mail settings are not ready: {0}")]
    NotConfigured(MailSettingsProblem),
    /// An address of the message does not parse. Nothing was sent.
    #[error("the mail {role} address is invalid")]
    InvalidAddress {
        /// Which address.
        role: MailAddressRole,
        /// Why lettre refused it (fixed text, never the address).
        #[source]
        source: AddressError,
    },
    /// lettre could not assemble the message. Nothing was sent.
    #[error("the mail message could not be assembled")]
    Message(#[source] Arc<lettre::error::Error>),
    /// The SMTP exchange failed, or the TLS parameters for it could not be built.
    #[error(transparent)]
    Smtp(SmtpFailure),
    /// The send did not finish within the send timeout and was abandoned. The server may still
    /// have accepted the mail.
    #[error("mail delivery timed out after {} ms", timeout.get().as_millis())]
    TimedOut {
        /// The timeout that ran out.
        timeout: MailSendTimeout,
    },
    /// The settings require TLS (`encryption_enabled`), but this crate was built without an SMTP
    /// TLS backend; the source names the feature to enable. Nothing was sent.
    #[error("the SMTP settings require TLS, which this build lacks")]
    Tls(#[source] TlsNotCompiled),
    /// An outbox delivery was sent after the dispatcher ended its claim (its `deliver` had
    /// returned or run past the send timeout). Nothing was sent: the row is handled by its next
    /// claim.
    #[error("the mail outbox claim ended before the send started")]
    ClaimEnded,
    /// An outbox `deliver` callback ended, with `Ok(())` or with its own error, without sending
    /// its delivery. Only the outbox dispatcher reports it; the callback's own error, if any, is
    /// in the dispatcher's log.
    #[error("mail outbox delivery returned without sending the mail")]
    NotSent,
}

impl MailDeliveryError {
    /// Whether this mail can never be delivered as it is: the SMTP server refused it with a
    /// permanent reply ([`SmtpFailureKind::Permanent`]), or the recipient address does not
    /// parse. Sending the same mail again fails the same way.
    ///
    /// Every other failure may pass on a later attempt: the server or the network recovers, or
    /// an operator fixes the settings (a refused login, [`SmtpFailureKind::Authentication`], is
    /// such a case even though its reply is 5yz). Whether to retry is the caller's decision; the
    /// outbox fails a permanent failure at once and retries the others within its attempt
    /// budget.
    #[must_use]
    pub const fn is_permanent(&self) -> bool {
        match self {
            Self::Smtp(failure) => matches!(failure.kind, SmtpFailureKind::Permanent),
            Self::InvalidAddress { role, .. } => matches!(role, MailAddressRole::Recipient),
            Self::NotConfigured(_)
            | Self::Message(_)
            | Self::TimedOut { .. }
            | Self::Tls(_)
            | Self::ClaimEnded
            | Self::NotSent => false,
        }
    }

    /// The failure's kind as a static `snake_case` string, for the `error_kind` log field: the
    /// variant, and for an SMTP failure its [`SmtpFailureKind`].
    pub(crate) const fn error_kind(&self) -> &'static str {
        match self {
            Self::NotConfigured(_) => "not_configured",
            Self::InvalidAddress { .. } => "invalid_address",
            Self::Message(_) => "message",
            Self::Smtp(failure) => failure.kind.as_str(),
            Self::TimedOut { .. } => "timed_out",
            Self::Tls(_) => "tls_not_compiled",
            Self::ClaimEnded => "claim_ended",
            Self::NotSent => "not_sent",
        }
    }
}

/// Why runtime settings cannot send ([`MailDeliveryError::NotConfigured`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailSettingsProblem {
    /// The SMTP host or the sender address is empty
    /// ([`crate::MailRuntimeSettings::is_configured`]).
    Missing,
    /// Only one of the SMTP username and password is set
    /// ([`crate::MailRuntimeSettings::is_ready_for_delivery`]).
    PartialCredentials,
}

impl fmt::Display for MailSettingsProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Missing => "the SMTP host or the sender address is not set",
            Self::PartialCredentials => {
                "the SMTP username and password must both be set or both be empty"
            }
        })
    }
}

/// Which address of a message [`MailDeliveryError::InvalidAddress`] refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailAddressRole {
    /// The sender address, from the runtime settings.
    Sender,
    /// The recipient address.
    Recipient,
}

impl fmt::Display for MailAddressRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Sender => "sender",
            Self::Recipient => "recipient",
        })
    }
}

/// What kind of SMTP failure a [`SmtpFailure`] is, from lettre's own signals (the reply code,
/// and its timeout and TLS flags), never from the reply text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmtpFailureKind {
    /// The server refused with a permanent (5yz) reply other than an authentication one: it
    /// will not accept this mail.
    Permanent,
    /// The server refused with a transient (4yz) reply.
    Transient,
    /// The server refused the login or requires one (530, 534, 535 or 538, RFC 4954): the
    /// settings need fixing, after which the same mail can be sent.
    Authentication,
    /// The connection or an I/O operation on it timed out.
    Timeout,
    /// The TLS parameters, handshake or session failed.
    Tls,
    /// The server's reply could not be read, or lettre's client failed.
    Protocol,
    /// Connecting failed, or the connection failed or closed.
    Connection,
}

impl SmtpFailureKind {
    /// The kind as a static `snake_case` string, prefixed `smtp_`, for the `error_kind` log
    /// field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permanent => "smtp_permanent",
            Self::Transient => "smtp_transient",
            Self::Authentication => "smtp_authentication",
            Self::Timeout => "smtp_timeout",
            Self::Tls => "smtp_tls",
            Self::Protocol => "smtp_protocol",
            Self::Connection => "smtp_connection",
        }
    }
}

/// An SMTP failure: its kind and reply code, with lettre's error kept inside.
///
/// lettre's error carries the server's reply text, which can echo addresses and other message
/// data, so `Display` and `Debug` show only [`Self::kind`] and [`Self::reply_code`], and the
/// error has no `source()`. [`Self::raw`] returns lettre's error; never log it.
#[derive(Clone)]
pub struct SmtpFailure {
    kind: SmtpFailureKind,
    reply_code: Option<u16>,
    /// `None` only for a refusal built by `refused` (test support): lettre's errors have no
    /// public constructor.
    raw: Option<Arc<lettre::transport::smtp::Error>>,
}

impl SmtpFailure {
    /// Classifies lettre's error by its own signals.
    pub(crate) fn new(error: lettre::transport::smtp::Error) -> Self {
        let status = error.status();
        let signal = if error.is_timeout() {
            Signal::Timeout
        } else if is_tls(&error) {
            Signal::Tls
        } else if error.is_response() || error.is_client() {
            Signal::Protocol
        } else {
            Signal::Connection
        };
        Self {
            kind: kind_of(status, signal),
            reply_code: status.map(u16::from),
            raw: Some(Arc::new(error)),
        }
    }

    /// A refusal with `reply_code`, for a product test's [`MailSender`](crate::MailSender) that
    /// stands in for a server (feature `test-support`; enable it in `[dev-dependencies]` only).
    ///
    /// It is classified by the same rule as a server's refusal with that code, so it is the
    /// same failure in every respect a caller can observe ([`Self::kind`], [`Self::reply_code`],
    /// `Display`, [`MailDeliveryError::is_permanent`], the outbox's retry or failure): a 5yz
    /// reply is [`SmtpFailureKind::Permanent`], except the login replies 530, 534, 535 and 538,
    /// which are [`SmtpFailureKind::Authentication`]; a 4yz reply is
    /// [`SmtpFailureKind::Transient`]. Only [`Self::raw`] differs: there is no lettre error, so
    /// it returns `None`.
    ///
    /// A test sender refusing every mail permanently returns
    /// `Err(MailDeliveryError::Smtp(SmtpFailure::refused(550).expect("a 5yz reply")))`.
    ///
    /// Returns `None` for a code that is not a refusal: outside 400 to 599, or with a second
    /// digit above 5 (RFC 5321 §4.2.1).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn refused(reply_code: u16) -> Option<Self> {
        let status = refusal_code(reply_code)?;
        Some(Self {
            // A reply code decides the kind whatever lettre's flags say.
            kind: kind_of(Some(status), Signal::Protocol),
            reply_code: Some(u16::from(status)),
            raw: None,
        })
    }

    /// The kind of failure.
    #[must_use]
    pub const fn kind(&self) -> SmtpFailureKind {
        self.kind
    }

    /// The server's reply code, for a refusal ([`SmtpFailureKind::Permanent`],
    /// [`SmtpFailureKind::Transient`] or [`SmtpFailureKind::Authentication`]).
    #[must_use]
    pub const fn reply_code(&self) -> Option<u16> {
        self.reply_code
    }

    /// lettre's error, with the server's reply text. Never log it: the text can echo
    /// addresses and message data. For an operator's one-off diagnosis only. `None` only for a
    /// refusal built by test support (`refused`), which has no lettre error.
    #[must_use]
    pub fn raw(&self) -> Option<&lettre::transport::smtp::Error> {
        self.raw.as_deref()
    }
}

impl fmt::Display for SmtpFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self.kind {
            SmtpFailureKind::Permanent => "the SMTP server refused the mail permanently",
            SmtpFailureKind::Transient => "the SMTP server refused the mail temporarily",
            SmtpFailureKind::Authentication => "the SMTP server refused the login",
            SmtpFailureKind::Timeout => "the SMTP connection timed out",
            SmtpFailureKind::Tls => "the SMTP TLS setup failed",
            SmtpFailureKind::Protocol => "the SMTP exchange failed",
            SmtpFailureKind::Connection => "the SMTP connection failed",
        })?;
        match self.reply_code {
            Some(code) => write!(formatter, " (reply {code})"),
            None => Ok(()),
        }
    }
}

impl fmt::Debug for SmtpFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SmtpFailure")
            .field("kind", &self.kind)
            .field("reply_code", &self.reply_code)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for SmtpFailure {}

/// What lettre says about a failure without a reply code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Timeout,
    Tls,
    Protocol,
    Connection,
}

/// The one classification of SMTP failures: a reply code decides (5yz permanent, except the
/// authentication codes of RFC 4954; 4yz transient), otherwise lettre's flags do.
fn kind_of(status: Option<Code>, signal: Signal) -> SmtpFailureKind {
    match status {
        Some(Code {
            severity: Severity::PermanentNegativeCompletion,
            category: Category::Unspecified3,
            detail: Detail::Zero | Detail::Four | Detail::Five | Detail::Eight,
        }) => SmtpFailureKind::Authentication,
        Some(Code {
            severity: Severity::PermanentNegativeCompletion,
            ..
        }) => SmtpFailureKind::Permanent,
        Some(Code {
            severity: Severity::TransientNegativeCompletion,
            ..
        }) => SmtpFailureKind::Transient,
        // lettre builds a status only from a negative reply; a positive one would be a client
        // error.
        Some(_) => SmtpFailureKind::Protocol,
        None => match signal {
            Signal::Timeout => SmtpFailureKind::Timeout,
            Signal::Tls => SmtpFailureKind::Tls,
            Signal::Protocol => SmtpFailureKind::Protocol,
            Signal::Connection => SmtpFailureKind::Connection,
        },
    }
}

/// The lettre code of a refusal (4yz or 5yz with a second digit of at most 5), or `None`.
#[cfg(any(test, feature = "test-support"))]
const fn refusal_code(reply_code: u16) -> Option<Code> {
    let severity = match reply_code / 100 {
        4 => Severity::TransientNegativeCompletion,
        5 => Severity::PermanentNegativeCompletion,
        _ => return None,
    };
    let category = match reply_code / 10 % 10 {
        0 => Category::Syntax,
        1 => Category::Information,
        2 => Category::Connections,
        3 => Category::Unspecified3,
        4 => Category::Unspecified4,
        5 => Category::MailSystem,
        _ => return None,
    };
    let detail = match reply_code % 10 {
        0 => Detail::Zero,
        1 => Detail::One,
        2 => Detail::Two,
        3 => Detail::Three,
        4 => Detail::Four,
        5 => Detail::Five,
        6 => Detail::Six,
        7 => Detail::Seven,
        8 => Detail::Eight,
        _ => Detail::Nine,
    };
    Some(Code {
        severity,
        category,
        detail,
    })
}

#[cfg(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
fn is_tls(error: &lettre::transport::smtp::Error) -> bool {
    error.is_tls()
}

/// Without a TLS backend no connection uses TLS, and lettre has no TLS error kind.
#[cfg(not(any(feature = "rustls-aws-lc-rs", feature = "native-tls")))]
const fn is_tls(_error: &lettre::transport::smtp::Error) -> bool {
    false
}

#[cfg(test)]
mod tests;
