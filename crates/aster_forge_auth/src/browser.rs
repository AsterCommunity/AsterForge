//! A browser's session transport (#734): the access, refresh and CSRF cookies of a browser
//! session, the CSRF and source checks of every cookie-authenticated unsafe request, and sign-out
//! from the cookies as the browser holds them (#732). The product builds one [`BrowserSessions`]
//! with its public origins and cookie prefix and hands it each request's headers as they are,
//! with the request's origin ([`BrowserRequest`]); Forge decides which credential the request
//! carries, refuses a forged one, and answers with the cookies to set or clear ([`Answered`]),
//! which the product copies onto its response with the request's transport
//! ([`BrowserSessions::transport`] of the same [`BrowserRequest`], then
//! [`CookieTransport::response_headers`], which adds `Cache-Control: no-store`).
//!
//! The cookies are `<prefix>-access`, `<prefix>-refresh` (both `HttpOnly`) and `<prefix>-csrf`
//! (read by the page's script, which sends it back in [`CSRF_HEADER`]), named with the product's
//! prefix and, for a request over HTTPS, the `__Host-` prefix ([`crate::cookies`]); each lives the
//! lifetime its token was issued with. A request with the access cookie and an unsafe method passes
//! only from a trusted source ([`RequestSourceMode::OptionalWhenPresent`]: a configured public
//! origin, or on a fresh install the request's own) with the double-submit token; a request with
//! `Authorization: Bearer` passes without (a page cannot make a browser send it).

use aster_forge_db::clock::WaitBound;

use crate::{AccountId, SessionId};
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

use crate::accounts::{AccountStoreError, Result};
use crate::cookies::{
    Answered, CookieHeaders, CookieIntent, CookieKind, CookiePrefix, CookieTransport, Reach,
};
use crate::sessions::{IssuedSession, LiveRequest, Refresh, RefreshRefusal, Sessions};
use crate::tokens::{Restriction, TokenLifetimes};

mod source;

pub use source::RequestSourceMode;
use source::{Refused, SourceHeaders};

/// The request header the page's script sends the CSRF cookie's value back in.
pub const CSRF_HEADER: &str = "X-CSRF-Token";

/// The session's access token.
const ACCESS: CookieKind = CookieKind::new("access", Reach::Server);
/// The session's refresh token.
const REFRESH: CookieKind = CookieKind::new("refresh", Reach::Server);
/// The double-submit token, which the page's script reads.
const CSRF: CookieKind = CookieKind::new("csrf", Reach::Script);

/// A request as it came in: its headers as it carries them (`None` when absent; a value that is
/// not UTF-8 as `"\u{fffd}"`, which never validates) and the origin the client-address
/// middleware resolved for it, from which [`BrowserSessions`] takes its cookie transport.
#[derive(Clone, Copy, Debug)]
pub struct BrowserRequest<'a> {
    /// The method (`GET`, `POST`, …).
    pub method: &'a str,
    /// Every `Cookie` header value, in order.
    pub cookie_headers: &'a [&'a str],
    /// The request's origin (`aster_forge_middleware::client_ip`'s `RequestOrigin`).
    pub request_origin: &'a RequestOrigin,
    /// The `Origin` header.
    pub origin: Option<&'a str>,
    /// The `Referer` header.
    pub referer: Option<&'a str>,
    /// The `Sec-Fetch-Site` header.
    pub sec_fetch_site: Option<&'a str>,
    /// The [`CSRF_HEADER`] header.
    pub csrf_token: Option<&'a str>,
    /// The `Authorization` header.
    pub authorization: Option<&'a str>,
}

impl BrowserRequest<'_> {
    fn source(&self) -> SourceHeaders<'_> {
        SourceHeaders {
            origin: self.origin,
            referer: self.referer,
            sec_fetch_site: self.sec_fetch_site,
        }
    }
}

/// Why a browser request was refused: answer `403`. The DEBUG log names the exact check, never a
/// header value or a token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserRefusal {
    /// The CSRF cookie or header is missing.
    CsrfMissing,
    /// The CSRF header does not match the cookie.
    CsrfInvalid,
    /// The request names an untrusted source, or none where one is required.
    UntrustedSource,
    /// A source header is malformed or too long.
    MalformedSource,
}

/// Which credential a request carries ([`BrowserSessions::authenticate`]).
#[derive(Debug)]
pub enum BrowserAuth {
    /// The access cookie, of a live session.
    Cookie(LiveRequest),
    /// `Authorization: Bearer`, an access token of a live session.
    Bearer(LiveRequest),
    /// No live credential: none, an expired or revoked one (the client refreshes).
    Anonymous,
    /// The access cookie on an unsafe request from an untrusted source or without the CSRF token.
    Refused(BrowserRefusal),
}

/// A browser session Forge issued or rotated, its tokens in the answer's cookies: the session,
/// its account's id and username, and its restriction ([`IssuedSession`]). The product answers
/// the client from these (where to go next, its audit), with no token and no rule of its own.
#[derive(Debug)]
pub struct BrowserSession {
    session: SessionId,
    account: AccountId,
    username: String,
    restriction: Restriction,
}

impl BrowserSession {
    /// The session.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    /// The session's account.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.account
    }

    /// The account's username, as the lock that issued the session read it.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The session's restriction, the one its access cookie carries.
    #[must_use]
    pub const fn restriction(&self) -> Restriction {
        self.restriction
    }
}

/// Proof that a request's source was checked, which [`BrowserSessions::issue`] takes: a session's
/// cookies are set only on a request whose source was checked. It has exactly two makers:
///
/// - the source check: [`BrowserSessions::check_source`], and the checks
///   [`BrowserSessions::refresh`] makes;
/// - an external sign-in's callback that signs the account in: the `checked` of
///   `ExternalSignIn::SignedIn` (feature `external`). The callback is the provider's redirect, a
///   top-level navigation from another site, which a browser sends with
///   `Sec-Fetch-Site: cross-site` and no `Origin`, and the source check refuses that in every
///   mode. Its flow is the proof instead: `begin_callback` takes the
///   callback only in the browser that started this sign-in (its `__Host-` binding cookie) with
///   the `state` that only this start's redirect carried, and consumes the flow, once. Another
///   site can neither read that `state` nor set that cookie, so it cannot sign a browser in
///   through someone else's callback (on plain HTTP the cookie has no `__Host-` prefix: the
///   deployment's choice, as for every cookie).
///
/// It is neither `Clone` nor `Copy`, and `issue` consumes it, so one proof answers one issue. It
/// says only that the request's source passed, in the mode the product chose
/// ([`RequestSourceMode`]), or that the request is the callback of a sign-in this browser started;
/// not which credential it carried. A client that authenticates with
/// `Authorization: Bearer` gets its new pair in the response body
/// ([`IssuedSession::into_tokens`]), and the product sets no cookie on its paths. A forgery from
/// another site's page always names its source and is refused; a request that names none is not a
/// browser's, so a cookie set on it reaches no browser another site could drive.
///
/// ```compile_fail,E0603
/// let _ = aster_forge_auth::browser::SourceChecked(());
/// ```
///
/// ```compile_fail,E0599
/// fn cloned(checked: aster_forge_auth::browser::SourceChecked) {
///     let _ = checked.clone();
/// }
/// ```
///
/// ```compile_fail,E0061
/// fn without_proof(
///     browser: &aster_forge_auth::browser::BrowserSessions,
///     issued: aster_forge_auth::sessions::IssuedSession,
/// ) {
///     let _ = browser.issue(issued);
/// }
/// ```
#[derive(Debug)]
#[must_use = "pass it to `BrowserSessions::issue`"]
pub struct SourceChecked(());

impl SourceChecked {
    /// The proof of an external sign-in's callback that signed the account in, the second maker
    /// (see the type). Crate-private, with one caller: the callback's `signed_in`, which answers
    /// `ExternalSignIn::SignedIn` from the login flow `begin_callback` consumed in the browser
    /// that started it, in the transaction that signs the account in.
    #[cfg(feature = "external")]
    pub(crate) const fn of_external_callback() -> Self {
        Self(())
    }
}

/// What [`BrowserSessions::refresh`] did.
#[derive(Debug)]
pub enum BrowserRefresh {
    /// The session's new pair, in the answer's cookies.
    Rotated(BrowserSession),
    /// Refused: the session's cookies are cleared, and the client signs in again.
    Refused(RefreshRefusal),
    /// A forged request: nothing changed, no cookie is touched.
    Rejected(BrowserRefusal),
}

/// What [`BrowserSessions::sign_out`] did. Every answer but a rejection clears the session's
/// cookies.
#[derive(Debug, PartialEq, Eq)]
pub enum SignOut {
    /// The session the cookies name was live, and is revoked: its refresh token is refused from
    /// now on. Its account's id and username, as the lock that revoked the session read them (the
    /// product's sign-out audit), whether the access cookie or, that token expired, the refresh
    /// cookie named it.
    Revoked {
        /// The session's account.
        account: AccountId,
        /// Its username.
        username: String,
    },
    /// The cookies named no live session (none, already revoked, expired).
    NothingLive,
    /// A forged request: nothing revoked, no cookie is touched.
    Rejected(BrowserRefusal),
}

/// The product's browser session transport over its [`Sessions`], with the public origins its
/// browsers use (the source check trusts exactly these; none configured yet, the request's own
/// origin), and the product's cookie prefix. Build it again when the public origins change.
#[derive(Clone, Debug)]
pub struct BrowserSessions {
    sessions: Sessions,
    public_origins: PublicSiteOrigins,
    prefix: CookiePrefix,
}

impl BrowserSessions {
    /// The transport of `sessions`, for browsers using `public_origins`, its cookies named with
    /// `prefix`.
    #[must_use]
    pub const fn new(
        sessions: Sessions,
        public_origins: PublicSiteOrigins,
        prefix: CookiePrefix,
    ) -> Self {
        Self {
            sessions,
            public_origins,
            prefix,
        }
    }

    /// The cookie transport of `request` ([`CookieTransport::for_request`] with its origin and
    /// these public origins and prefix): what the product renders this request's answers with.
    #[must_use]
    pub fn transport(&self, request: &BrowserRequest<'_>) -> CookieTransport {
        CookieTransport::for_request(request.request_origin, &self.public_origins, self.prefix)
    }

    /// The name of the CSRF cookie for `request`, for the page's script, which reads it and sends
    /// its value back in [`CSRF_HEADER`]: the product hands it to its frontend with the page (the
    /// one name rule stays Forge's).
    #[must_use]
    pub fn csrf_cookie_name(&self, request: &BrowserRequest<'_>) -> String {
        self.transport(request).stem(CSRF)
    }

    /// `request`'s cookies, under its transport.
    fn cookies<'a>(&self, request: &BrowserRequest<'a>) -> CookieHeaders<'a> {
        CookieHeaders::new(request.cookie_headers, self.transport(request))
    }

    /// The credential `request` carries. The access cookie wins over `Authorization: Bearer`; with
    /// the cookie, an unsafe method must come from a trusted source with the double-submit token.
    /// A live session reads its row and account (two primary-key reads, [`Sessions::live`]).
    ///
    /// # Errors
    ///
    /// As [`Sessions::live`].
    pub async fn authenticate(&self, request: &BrowserRequest<'_>) -> Result<BrowserAuth> {
        let cookies = self.cookies(request);
        if let Some(access) = cookies.one(ACCESS) {
            if source::is_unsafe(request.method)
                && let Err(refused) = self.check_csrf(request, cookies)
            {
                return Ok(BrowserAuth::Refused(refused.logged()));
            }
            return Ok(match self.sessions.live(access).await? {
                Some(live) => BrowserAuth::Cookie(live),
                None => BrowserAuth::Anonymous,
            });
        }
        let bearer = request
            .authorization
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|token| !token.is_empty());
        Ok(match bearer {
            Some(token) => match self.sessions.live(token).await? {
                Some(live) => BrowserAuth::Bearer(live),
                None => BrowserAuth::Anonymous,
            },
            None => BrowserAuth::Anonymous,
        })
    }

    /// Whether `request` comes from a trusted source: the proof [`Self::issue`] takes. Every
    /// route that sets a session's cookies checks it first, but an external sign-in's callback
    /// (below), in one of two modes:
    /// [`RequestSourceMode::OptionalWhenPresent`] for every step that has no session yet (the
    /// password and passkey sign-in, the second-factor step, the first setup, a registration, an
    /// invitation's acceptance) and for a cookie session's own new pair (a password change, the
    /// access review's finish); [`RequestSourceMode::Required`] only for a step of the external
    /// sign-in started from a page. [`Self::refresh`] checks its
    /// request itself, and an external sign-in's callback (the provider's redirect, which this
    /// check refuses) gets its proof with the answer that signs the account in
    /// ([`SourceChecked`]). Until public
    /// origins are configured it trusts the request's own origin, so a DNS-rebinding page passes
    /// it: an unconfigured install has no rebinding defence for the steps that have no session
    /// yet (such a page holds no session's cookies).
    ///
    /// # Errors
    ///
    /// The [`BrowserRefusal`]: answer `403`, and set no cookie.
    pub fn check_source(
        &self,
        request: &BrowserRequest<'_>,
        mode: RequestSourceMode,
    ) -> std::result::Result<SourceChecked, BrowserRefusal> {
        self.source_of(request, mode).map_err(Refused::logged)
    }

    /// The cookies of the session `issued` (a sign-in, a password change, a refresh) on a request
    /// whose source was `checked`: its access and refresh tokens and a fresh CSRF token, each
    /// living until its token expires; the answer is the session with its account and
    /// restriction.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`].
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the proof is consumed: one proof answers one issue"
    )]
    pub fn issue(
        &self,
        checked: SourceChecked,
        issued: IssuedSession,
    ) -> Result<Answered<BrowserSession>> {
        let SourceChecked(()) = checked;
        let now = self
            .sessions
            .clock()
            .now_unlocked(WaitBound::NoLock)
            .map_err(AccountStoreError::Clock)?
            .timestamp();
        let left = |expires_at: i64| {
            std::time::Duration::from_secs(
                u64::try_from(expires_at.saturating_sub(now)).unwrap_or(0),
            )
        };
        let (session, account, username, restriction, tokens) = issued.into_parts();
        let refresh_left = left(tokens.refresh_expires_at);
        Ok(Answered::new(
            BrowserSession {
                session,
                account,
                username,
                restriction,
            },
            vec![
                ACCESS.set(None, &tokens.access_token, left(tokens.access_expires_at)),
                REFRESH.set(None, &tokens.refresh_token, refresh_left),
                CSRF.set(None, &source::new_csrf_token(), refresh_left),
            ],
        ))
    }

    /// The intents that clear the session's three cookies, for the one answer that ends the
    /// browser's session outside this type: the product revoking the session the request itself
    /// runs in (Ygg's and Drive's `DELETE /auth/sessions/{id}` on the current one). A refused
    /// refresh and a sign-out carry them already.
    #[must_use]
    pub fn cleared(&self) -> Vec<CookieIntent> {
        vec![ACCESS.clear(None), REFRESH.clear(None), CSRF.clear(None)]
    }

    /// Rotates the session of the refresh cookie `request` carries (never a token in a body),
    /// after the source and double-submit checks: a new pair living `lifetimes`
    /// ([`Sessions::refresh`]).
    ///
    /// # Errors
    ///
    /// As [`Sessions::refresh`].
    pub async fn refresh(
        &self,
        request: &BrowserRequest<'_>,
        lifetimes: TokenLifetimes,
    ) -> Result<Answered<BrowserRefresh>> {
        let cookies = self.cookies(request);
        let checked = match self.check_csrf(request, cookies) {
            Ok(checked) => checked,
            Err(refused) => {
                return Ok(Answered::new(
                    BrowserRefresh::Rejected(refused.logged()),
                    Vec::new(),
                ));
            }
        };
        let Some(token) = cookies.one(REFRESH) else {
            return Ok(Answered::new(
                BrowserRefresh::Refused(RefreshRefusal::Invalid),
                self.cleared(),
            ));
        };
        match self.sessions.refresh(token, lifetimes).await? {
            Refresh::Rotated(issued) => {
                let issued = self.issue(checked, issued)?;
                Ok(Answered::new(
                    BrowserRefresh::Rotated(issued.answer),
                    issued.cookies,
                ))
            }
            Refresh::Refused(why) => {
                Ok(Answered::new(BrowserRefresh::Refused(why), self.cleared()))
            }
        }
    }

    /// Signs the browser out: revokes the session its access cookie names, or, the access token
    /// expired, the one its refresh cookie names (#732), and clears the three cookies. With a
    /// session cookie the request passes the source and double-submit checks first.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Clock`] and [`AccountStoreError::Database`]: nothing was revoked, and
    /// the cookies stay (answer the error; the client retries).
    pub async fn sign_out(&self, request: &BrowserRequest<'_>) -> Result<Answered<SignOut>> {
        let cookies = self.cookies(request);
        let (access, refresh) = (cookies.one(ACCESS), cookies.one(REFRESH));
        if (access.is_some() || refresh.is_some())
            && let Err(refused) = self.check_csrf(request, cookies)
        {
            return Ok(Answered::new(
                SignOut::Rejected(refused.logged()),
                Vec::new(),
            ));
        }
        let answer = match self.sessions.revoke_presented(access, refresh).await? {
            Some(account) => SignOut::Revoked {
                account: account.id(),
                username: account.username().to_owned(),
            },
            None => SignOut::NothingLive,
        };
        Ok(Answered::new(answer, self.cleared()))
    }

    /// The source check, one of the two makers of [`SourceChecked`].
    fn source_of(
        &self,
        request: &BrowserRequest<'_>,
        mode: RequestSourceMode,
    ) -> std::result::Result<SourceChecked, Refused> {
        source::check_source(
            request.source(),
            request.request_origin,
            &self.public_origins,
            mode,
        )?;
        Ok(SourceChecked(()))
    }

    /// The checks of a cookie-authenticated unsafe request: a trusted source, then the
    /// double-submit token.
    fn check_csrf(
        &self,
        request: &BrowserRequest<'_>,
        cookies: CookieHeaders<'_>,
    ) -> std::result::Result<SourceChecked, Refused> {
        let checked = self.source_of(request, RequestSourceMode::OptionalWhenPresent)?;
        source::check_token(cookies.one(CSRF), request.csrf_token)?;
        Ok(checked)
    }
}
