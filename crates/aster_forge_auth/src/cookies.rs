//! The browser cookies of Forge's flows (#729, #734): Forge decides which cookie to set or clear
//! and answers with a [`CookieIntent`]; the product renders it with its one [`CookieTransport`]
//! ([`CookieTransport::render`], or [`CookieTransport::response_headers`] for a whole response)
//! and copies the headers onto its response. To read, the product hands Forge the request's raw
//! `Cookie` headers ([`CookieHeaders`]). The name, the `__Host-` prefix, the attributes, the
//! lifetime, which cookies a step checks and when one is cleared are Forge's: a threat-model row
//! that depends on them holds whatever the product's web framework.
//!
//! Every cookie here is `SameSite=Lax` and `Path=/`, and `HttpOnly` except the session's CSRF
//! token, which the page's script reads to send it back as a header. Over
//! HTTPS it is `Secure` and named with the `__Host-` prefix, so no subdomain or other path can set
//! it. Over plain HTTP, the operator's choice (a LAN install),
//! it is neither: browsers drop `Secure` cookies over plain HTTP, and `__Host-` requires `Secure`,
//! so a sibling subdomain can plant one. Every name starts with the product's own prefix
//! ([`CookiePrefix`]): cookies do not isolate by port, so two products on one host keep
//! apart only by name.

use std::time::Duration;

use aster_forge_utils::net;
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

/// A request's cookie transport: whether the browser came over HTTPS, and the prefix the
/// product's cookie names start with. Built for each request ([`Self::for_request`]) and used for
/// everything that request reads ([`CookieHeaders::new`]) and sets ([`Self::render`],
/// [`Self::response_headers`]): the browser sends the next request to the same origin, so a cookie
/// set under one transport is read back under the same one.
///
/// It follows the origin the browser used, never the listener alone: behind a TLS-terminating
/// proxy (the common deployment) the process listens on plain HTTP
/// (`aster_forge_utils::net::Scheme::Http`, the listener's own TLS state, which the
/// client-address middleware needs) while browsers reach it over HTTPS, and its cookies must be
/// `Secure` and `__Host-`. The request's [`RequestOrigin`] carries the browser's scheme (a
/// trusted proxy's `X-Forwarded-Proto`); the listener's scheme is only its fallback. Cookies are
/// scoped per host, and a host's `__Host-` and unprefixed names are two cookies, so each origin
/// gets its own attributes: one install served at `https://drive.example.com` and
/// `http://192.168.1.10` sets `Secure` cookies on the first and plain ones on the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CookieTransport {
    scheme: Scheme,
    prefix: &'static str,
}

/// Whether the request's browser came over HTTPS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    /// Cookies are `Secure` and carry the `__Host-` prefix.
    Https,
    /// Plain HTTP, the operator's choice: cookies are neither `Secure` nor
    /// `__Host-` (browsers drop `Secure` cookies over plain HTTP, and `__Host-` requires it), so
    /// the prefix's guarantees are lost and they travel in clear.
    PlainHttp,
}

/// The product's cookie name prefix (`ygg`, `drive`), checked once at startup: cookies do not
/// isolate by port, so two products on one host keep apart only by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CookiePrefix(&'static str);

/// [`CookiePrefix::new`] refused the prefix: the product does not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a cookie name prefix must be a non-empty RFC 6265 token")]
pub struct CookiePrefixError;

impl CookiePrefix {
    /// `prefix`, checked.
    ///
    /// # Errors
    ///
    /// [`CookiePrefixError`] when `prefix` is empty or not an RFC 6265 token (a control
    /// character, a space, or one of `()<>@,;:\\"/[]?={}`).
    pub fn new(prefix: &'static str) -> Result<Self, CookiePrefixError> {
        if prefix.is_empty() || !prefix.bytes().all(is_token_byte) {
            return Err(CookiePrefixError);
        }
        Ok(Self(prefix))
    }
}

impl CookieTransport {
    /// The transport of a request that came in on `request` (the client-address middleware's
    /// [`RequestOrigin`]), its cookies named `[__Host-]<prefix>-<kind>[-<suffix>]`.
    ///
    /// Decided by host: a request at the host (and port) of a configured public origin
    /// ([`PublicSiteOrigins::scheme_for`]) gets that origin's scheme, so an `https` origin keeps
    /// `Secure` and `__Host-` even when a proxy outside the trusted list terminated TLS and the
    /// request reads as `http` (a real plain-HTTP visit to that host then gets cookies its browser
    /// drops, so the misconfiguration shows instead of hiding). An unmatched request, or any on a
    /// fresh install, takes its own scheme (the connection's, or a trusted proxy's, even with a
    /// missing or unparsable `Host`), and nothing is refused over plain HTTP (the operator's
    /// choice); a forwarded scheme other than `http` and `https` is plain HTTP.
    #[must_use]
    pub fn for_request(
        request: &RequestOrigin,
        public_origins: &PublicSiteOrigins,
        prefix: CookiePrefix,
    ) -> Self {
        let scheme = match public_origins.scheme_for(request).or(request.scheme()) {
            Some(net::Scheme::Https) => Scheme::Https,
            Some(net::Scheme::Http) | None => Scheme::PlainHttp,
        };
        Self {
            scheme,
            prefix: prefix.0,
        }
    }

    /// The `Set-Cookie` header of `intent`, with every attribute Forge sets: the one assembler.
    #[must_use]
    pub fn render(self, intent: &CookieIntent) -> SetCookie {
        let name = self.name(intent.kind, intent.suffix.as_deref());
        let (value, max_age) = match &intent.action {
            Action::Set { value, max_age } => (value.as_str(), max_age.as_secs()),
            Action::Clear => ("", 0),
        };
        let http_only = match intent.kind.reach {
            Reach::Server => "; HttpOnly",
            Reach::Script => "",
        };
        let secure = match self.scheme {
            Scheme::Https => "; Secure",
            Scheme::PlainHttp => "",
        };
        SetCookie(format!(
            "{name}={value}; Max-Age={max_age}; Path=/{http_only}; SameSite=Lax{secure}"
        ))
    }

    /// The headers of a response that carries `cookies`: a `Set-Cookie` per intent, then
    /// `Cache-Control: no-store` ([`NO_STORE`]), which every response carrying credentials needs
    /// (RFC 9111 lets a shared cache store a `Set-Cookie` response). Append each, in order.
    #[must_use]
    pub fn response_headers(self, cookies: &[CookieIntent]) -> Vec<(&'static str, String)> {
        cookies
            .iter()
            .map(|intent| ("Set-Cookie", self.render(intent).0))
            .chain(std::iter::once(("Cache-Control", NO_STORE.to_owned())))
            .collect()
    }

    /// The name of a cookie of `kind`, with `suffix` for a kind of one cookie per flow.
    fn name(self, kind: CookieKind, suffix: Option<&str>) -> String {
        let host = match self.scheme {
            Scheme::Https => "__Host-",
            Scheme::PlainHttp => "",
        };
        match suffix {
            Some(suffix) => format!("{host}{}-{}-{suffix}", self.prefix, kind.base),
            None => format!("{host}{}-{}", self.prefix, kind.base),
        }
    }

    /// The start every name of `kind` shares, and the whole name of a kind without suffixes:
    /// `[__Host-]<prefix>-<base>`.
    pub(crate) fn stem(self, kind: CookieKind) -> String {
        self.name(kind, None)
    }
}

/// The `Cache-Control` value of every response that carries credentials: in cookies
/// ([`CookieTransport::response_headers`] adds it) or in a body (a bearer token in JSON, which
/// the product sets it on itself).
pub const NO_STORE: &str = "no-store";

/// Whether `byte` may appear in an RFC 6265 cookie name (a token): visible ASCII but the
/// separators.
const fn is_token_byte(byte: u8) -> bool {
    byte > 0x20
        && byte < 0x7f
        && !matches!(
            byte,
            b'(' | b')'
                | b'<'
                | b'>'
                | b'@'
                | b','
                | b';'
                | b':'
                | b'\\'
                | b'"'
                | b'/'
                | b'['
                | b']'
                | b'?'
                | b'='
                | b'{'
                | b'}'
        )
}

/// A cookie a flow sets or clears: render it with [`CookieTransport::render`] and copy the header
/// onto the response. `Debug` hides the value (a secret).
#[derive(Clone, PartialEq, Eq)]
pub struct CookieIntent {
    kind: CookieKind,
    suffix: Option<String>,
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

/// Whether an intent sets its cookie, with its value and lifetime, or clears it.
#[derive(Clone, PartialEq, Eq)]
enum Action {
    Set { value: String, max_age: Duration },
    Clear,
}

/// A flow's answer and the cookies it sets or clears with it: render them with the product's
/// [`CookieTransport`] ([`CookieTransport::response_headers`]) and copy them onto the response,
/// whatever the answer.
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
/// [`CookieTransport`]: only cookies with its scheme's prefix and the product's own name prefix
/// count. Forge picks its own cookies of a kind from them and checks the **last** eight: browsers
/// send older cookies first (RFC 6265 §5.4), so the newest sign-in is always checked, however many
/// older ones the browser still keeps. Reordering the values breaks that.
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

    /// Every `name=value` pair of the request, newest first.
    fn pairs(self) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.values
            .iter()
            .rev()
            .flat_map(|header| header.rsplit(';'))
            .filter_map(|pair| pair.trim().split_once('='))
    }

    /// The cookies of `kind` the request carries, the last [`MAX_COOKIES_CHECKED`] of them, in
    /// order. Only a suffix Forge could have written (`[0-9a-z]`) counts, so a clearing
    /// `Set-Cookie` never echoes anything else back.
    pub(crate) fn of(self, kind: CookieKind) -> Vec<FoundCookie<'a>> {
        let stem = self.transport.stem(kind);
        let mut found: Vec<FoundCookie<'a>> = self
            .pairs()
            .filter_map(|(name, value)| {
                let suffix = name.strip_prefix(stem.as_str())?.strip_prefix('-')?;
                let forge_written = !suffix.is_empty()
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase());
                forge_written.then_some(FoundCookie {
                    kind,
                    suffix,
                    value,
                })
            })
            .take(MAX_COOKIES_CHECKED)
            .collect();
        found.reverse();
        found
    }

    /// The value of the one cookie of `kind` (a kind without suffixes), the newest when the
    /// request carries it twice.
    pub(crate) fn one(self, kind: CookieKind) -> Option<&'a str> {
        let name = self.transport.stem(kind);
        self.pairs()
            .find(|(found, _)| *found == name)
            .map(|(_, value)| value)
    }
}

/// The most cookies of one kind a step checks: the last ones of the request.
pub(crate) const MAX_COOKIES_CHECKED: usize = 8;

/// Who may read a kind of cookie in the browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The server only: `HttpOnly`.
    Server,
    /// The page's script too: the session's CSRF token, which it sends back as a header.
    Script,
}

/// A kind of cookie: its name base and who may read it. Each domain defines its kinds next to the
/// mechanism they serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CookieKind {
    base: &'static str,
    reach: Reach,
}

impl CookieKind {
    pub(crate) const fn new(base: &'static str, reach: Reach) -> Self {
        Self { base, reach }
    }

    /// The cookie of this kind carrying `value` for `max_age`: named with `suffix` for a kind of
    /// one cookie per flow (a sign-in's id), else the kind's one cookie.
    pub(crate) fn set(self, suffix: Option<&str>, value: &str, max_age: Duration) -> CookieIntent {
        CookieIntent {
            kind: self,
            suffix: suffix.map(str::to_owned),
            action: Action::Set {
                value: value.to_owned(),
                max_age,
            },
        }
    }

    /// The intent that removes this kind's cookie named with `suffix` from the browser.
    pub(crate) fn clear(self, suffix: Option<&str>) -> CookieIntent {
        CookieIntent {
            kind: self,
            suffix: suffix.map(str::to_owned),
            action: Action::Clear,
        }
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
        self.kind.clear(Some(self.suffix))
    }
}

#[cfg(test)]
pub(crate) mod tests;
