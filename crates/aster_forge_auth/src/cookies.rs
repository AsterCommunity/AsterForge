//! The browser cookies of Forge's flows (#729): Forge decides which cookie to set or clear and
//! answers with a [`CookieIntent`]; the product renders it with its one [`CookieTransport`]
//! ([`CookieTransport::render`]) and copies the [`SetCookie`] onto its response. To read, the
//! product hands Forge the request's raw `Cookie` headers ([`CookieHeaders`]). The name, the
//! `__Host-` prefix, the attributes, the lifetime, which cookies a step checks and when one is
//! cleared are Forge's: a threat-model row that depends on them holds whatever the product's web
//! framework.
//!
//! Every cookie here is `HttpOnly`, `SameSite=Lax` and `Path=/`; over [`CookieTransport::Https`]
//! it is `Secure` and named with the `__Host-` prefix, so no subdomain or other path can set it.
//! Each kind of cookie (the external sign-in's browser proof, the pending second-factor sign-in)
//! has a name base of its own, and each cookie of a kind a suffix of its own, so a browser keeps
//! one cookie per sign-in it started.

use std::time::Duration;

/// How the product is reached, chosen once at startup from its public URL: the one answer to
/// "is this HTTPS" for every cookie Forge's flows set ([`Self::render`]) and read
/// ([`CookieHeaders::new`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieTransport {
    /// Over HTTPS: cookies are `Secure` and carry the `__Host-` prefix.
    Https,
    /// Plain HTTP on a development machine: cookies are neither `Secure` nor `__Host-`, so a
    /// subdomain or another path could set them. Never in production: every cookie it renders
    /// logs a warning the first time.
    PlainHttpDevelopment,
}

impl CookieTransport {
    /// The `Set-Cookie` header of `intent`, with every attribute Forge sets: the one assembler.
    #[must_use]
    pub fn render(self, intent: &CookieIntent) -> SetCookie {
        if self == Self::PlainHttpDevelopment {
            warn_plain_http();
        }
        let name = intent.kind.name(self, &intent.suffix);
        let secure = match self {
            Self::Https => "; Secure",
            Self::PlainHttpDevelopment => "",
        };
        let (value, max_age) = match &intent.action {
            Action::Set { value } => (value.as_str(), intent.kind.max_age.as_secs()),
            Action::Clear => ("", 0),
        };
        SetCookie(format!(
            "{name}={value}; Max-Age={max_age}; Path=/; HttpOnly; SameSite=Lax{secure}"
        ))
    }

    /// The prefix of every cookie name.
    const fn prefix(self) -> &'static str {
        match self {
            Self::Https => "__Host-aster-forge-",
            Self::PlainHttpDevelopment => "aster-forge-",
        }
    }
}

/// Logs, once per process, that cookies go out without `Secure` and `__Host-`.
fn warn_plain_http() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        aster_forge_logging::warn!(
            reason = "plain_http_development",
            "auth cookies are rendered without Secure and the __Host- prefix: development only"
        );
    });
}

/// A cookie a flow sets or clears: render it with [`CookieTransport::render`] and copy the header
/// onto the response. `Debug` hides the value (a secret).
#[derive(Clone, PartialEq, Eq)]
pub struct CookieIntent {
    kind: CookieKind,
    suffix: String,
    action: Action,
}

impl std::fmt::Debug for CookieIntent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CookieIntent")
            .field("kind", &self.kind.base)
            .field(
                "action",
                &match self.action {
                    Action::Set { .. } => "set",
                    Action::Clear => "clear",
                },
            )
            .finish_non_exhaustive()
    }
}

/// Whether an intent sets its cookie, with its value, or clears it.
#[derive(Clone, PartialEq, Eq)]
enum Action {
    #[cfg_attr(
        not(any(feature = "mfa", feature = "external")),
        expect(
            dead_code,
            reason = "only the flows that set cookies build these (`mfa`, `external`)"
        )
    )]
    Set {
        value: String,
    },
    Clear,
}

/// A flow's answer and the cookies it sets or clears with it: render each with the product's
/// [`CookieTransport`] and copy them onto the response, whatever the answer.
#[derive(Debug)]
#[must_use = "the cookies go onto the response"]
pub struct Answered<T> {
    /// The flow's answer.
    pub answer: T,
    /// The cookies to set or clear, in order.
    pub cookies: Vec<CookieIntent>,
}

impl<T> Answered<T> {
    /// `answer`, with `cookies`.
    #[cfg_attr(
        not(feature = "external"),
        expect(dead_code, reason = "only the external sign-in answers with cookies")
    )]
    pub(crate) const fn new(answer: T, cookies: Vec<CookieIntent>) -> Self {
        Self { answer, cookies }
    }
}

/// One `Set-Cookie` header value for the response: copy it as it is (`Set-Cookie: <value>`), one
/// header per value. `Debug` hides it (it carries a secret).
#[derive(Clone, PartialEq, Eq)]
pub struct SetCookie(String);

impl SetCookie {
    /// The header's value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SetCookie {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SetCookie(..)")
    }
}

/// The request's raw `Cookie` header values, exactly as the request carries them and in its
/// order (one value per header line; a browser sends one), read under the product's
/// [`CookieTransport`]: over HTTPS only `__Host-` cookies count. Forge picks its own cookies of a
/// kind from them and checks the **last** eight: browsers send older cookies
/// first (RFC 6265 §5.4), so the newest sign-in is always checked, however many older ones the
/// browser still keeps. Reordering the values breaks that.
#[derive(Clone, Copy, Debug)]
pub struct CookieHeaders<'a> {
    values: &'a [&'a str],
    transport: CookieTransport,
}

impl<'a> CookieHeaders<'a> {
    /// The `Cookie` header values of the request, in order, under `transport`.
    #[must_use]
    pub const fn new(values: &'a [&'a str], transport: CookieTransport) -> Self {
        Self { values, transport }
    }

    /// The cookies of `kind` the request carries, the last [`MAX_COOKIES_CHECKED`] of them, in
    /// order.
    pub(crate) fn of(self, kind: CookieKind) -> Vec<FoundCookie<'a>> {
        let prefix = self.transport.prefix();
        let mut found: Vec<FoundCookie<'a>> = self
            .values
            .iter()
            .flat_map(|header| header.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .filter_map(|(name, value)| {
                let suffix = name
                    .strip_prefix(prefix)?
                    .strip_prefix(kind.base)?
                    .strip_prefix('-')?;
                (!suffix.is_empty()).then_some(FoundCookie {
                    kind,
                    suffix,
                    value,
                })
            })
            .collect();
        let older = found.len().saturating_sub(MAX_COOKIES_CHECKED);
        found.drain(..older);
        found
    }
}

/// The most cookies of one kind a step checks: the last ones of the request.
pub(crate) const MAX_COOKIES_CHECKED: usize = 8;

/// A kind of cookie: its name base and lifetime. Each domain defines its kinds next to the
/// mechanism they serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CookieKind {
    base: &'static str,
    max_age: Duration,
}

impl CookieKind {
    pub(crate) const fn new(base: &'static str, max_age: Duration) -> Self {
        Self { base, max_age }
    }

    /// The cookie of this kind named with `suffix` (unique per cookie: a sign-in's id), carrying
    /// `value`.
    #[cfg_attr(
        not(any(feature = "mfa", feature = "external")),
        expect(
            dead_code,
            reason = "only the flows that set cookies build these (`mfa`, `external`)"
        )
    )]
    pub(crate) fn set(self, suffix: &str, value: &str) -> CookieIntent {
        CookieIntent {
            kind: self,
            suffix: suffix.to_owned(),
            action: Action::Set {
                value: value.to_owned(),
            },
        }
    }

    fn name(self, transport: CookieTransport, suffix: &str) -> String {
        format!("{}{}-{suffix}", transport.prefix(), self.base)
    }
}

/// A cookie of a kind the request carried.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FoundCookie<'a> {
    kind: CookieKind,
    suffix: &'a str,
    value: &'a str,
}

impl FoundCookie<'_> {
    /// Its value.
    pub(crate) const fn value(&self) -> &str {
        self.value
    }

    /// The intent that removes it from the browser.
    pub(crate) fn clear(&self) -> CookieIntent {
        CookieIntent {
            kind: self.kind,
            suffix: self.suffix.to_owned(),
            action: Action::Clear,
        }
    }
}

#[cfg(test)]
mod tests;
