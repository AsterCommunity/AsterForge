//! Starting a sign-in through a provider and taking its callback: [`ExternalFlows::start_login`],
//! [`ExternalFlows::begin_callback`].

use std::time::Duration;

use crate::AuthConnection;
use crate::stage::Flow;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use rand::RngExt as _;

use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::external::store::ProviderId;
use crate::external::store::flows::{
    BrowserBinding, FlowLifetime, LoginFlow, NewLoginFlow, StateHash,
};
use aster_forge_external_auth::flow::ExternalAuthCallback;
use aster_forge_external_auth::provider::{ExternalAuthProviderConfig, ExternalAuthProviderDriver};

/// How long a login flow waits for its callback: 10 minutes.
pub(super) const LOGIN_FLOW_SECS: u32 = 600;

/// How long the browser's sign-in cookie must live: the login flow's wait for its callback, then
/// the longest a pending sign-in lives after that callback, during which the mail step, its mailed
/// link and the link page check the same cookie: 70 minutes.
const BROWSER_PROOF_SECS: u32 = LOGIN_FLOW_SECS.saturating_add(super::mail_step::STEP_CAP_SECS);

/// [`LoginStart::cookie_max_age`].
pub(super) const COOKIE_MAX_AGE: Duration = Duration::from_secs(widen(BROWSER_PROOF_SECS));

/// `secs` as a `u64`, in a constant (`u64::from` is not `const`).
#[expect(
    clippy::cast_lossless,
    reason = "u32 to u64 never loses a value, and `u64::from` can't be called in a constant"
)]
const fn widen(secs: u32) -> u64 {
    secs as u64
}

/// The most browser cookies a step is checked against: the last ones the product passes. A
/// browser with several sign-ins started keeps one cookie each, so the product names each
/// sign-in's cookie apart (a suffix per flow); with one fixed name, a second start overwrites
/// the first, whose callback is then refused.
pub const MAX_BROWSER_PROOFS: usize = 8;

/// A started sign-in: send the browser to `authorization_url`, with `browser_secret` in a new
/// `HttpOnly`, `SameSite=Lax`, `__Host-` cookie that lives `cookie_max_age`. On plain HTTP the
/// cookie can't carry the `__Host-` prefix, and loses its guarantee (no subdomain or other path
/// can set it): a development setup only. `Debug` hides the secret.
pub struct LoginStart {
    /// Where to send the browser.
    pub authorization_url: String,
    /// The cookie's value: only this browser continues the sign-in.
    pub browser_secret: String,
    /// The cookie's `Max-Age`, the one lifetime to give it: it covers every step that checks the
    /// cookie, the callback (the login flow waits 10 minutes for it) and the pending sign-in after
    /// it (the mail step, its mailed link and the link page, at most 60 minutes after the
    /// callback): 70 minutes. Forge bounds the sign-in itself, so a cookie that outlives it
    /// continues nothing; a shorter one fails the later steps.
    pub cookie_max_age: Duration,
}

impl std::fmt::Debug for LoginStart {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoginStart")
            .field("cookie_max_age", &self.cookie_max_age)
            .finish_non_exhaustive()
    }
}

/// The browser's sign-in cookie values, of which the last [`MAX_BROWSER_PROOFS`] are checked (the
/// earlier ones are ignored).
///
/// Pass them in the order of the request's `Cookie` header: browsers send older cookies first
/// (RFC 6265 §5.4), so the newest sign-in is always among those checked, however many older
/// sign-in cookies the browser still keeps. Clear a sign-in's cookie once it ended (signed in,
/// refused, or "start again") where the product can name it, as one named after the sign-in's
/// `state` can be at its callback; any other expires after [`LoginStart::cookie_max_age`].
#[derive(Clone, Copy)]
pub struct BrowserProofs<'a>(&'a [&'a str]);

impl<'a> BrowserProofs<'a> {
    /// The cookie values the request carried, in its `Cookie` header's order.
    #[must_use]
    pub const fn new(values: &'a [&'a str]) -> Self {
        Self(values)
    }

    /// The bindings of the last [`MAX_BROWSER_PROOFS`] values: the newest cookies.
    pub(super) fn bindings(self) -> impl Iterator<Item = BrowserBinding> + 'a {
        let older = self.0.len().saturating_sub(MAX_BROWSER_PROOFS);
        self.0
            .iter()
            .skip(older)
            .map(|value| BrowserBinding::of(value))
    }
}

impl std::fmt::Debug for BrowserProofs<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserProofs")
            .field("count", &self.0.len())
            .finish()
    }
}

/// A callback whose login flow was consumed in the browser that started it: exchange its code with
/// the driver ([`Self::exchange`]), with no transaction open, then
/// [`ExternalFlows::finish_callback`].
#[derive(Debug)]
pub struct LoginCallback {
    pub(super) flow: LoginFlow,
}

impl LoginCallback {
    /// The provider the sign-in started with.
    #[must_use]
    pub const fn provider(&self) -> ProviderId {
        self.flow.provider()
    }

    /// Where the browser goes after the sign-in.
    #[must_use]
    pub fn return_path(&self) -> &str {
        self.flow.return_path()
    }

    /// The driver's callback for the provider's `code`.
    #[must_use]
    pub fn exchange(&self, code: String) -> ExternalAuthCallback {
        ExternalAuthCallback {
            code,
            nonce: self.flow.nonce().map(str::to_owned),
            pkce_verifier: self.flow.pkce_verifier().map(str::to_owned),
            redirect_uri: self.flow.redirect_uri().to_owned(),
        }
    }
}

impl<H: ExternalHooks> ExternalFlows<H> {
    /// Starts a sign-in through `provider` with `driver`: the authorization URL for
    /// `redirect_uri`, the login flow (the state's hash, the browser's binding, the nonce and
    /// PKCE verifier, `return_path`, already normalized by the product) for 10 minutes, and the
    /// browser cookie's lifetime ([`LoginStart::cookie_max_age`]).
    ///
    /// # Errors
    ///
    /// [`ExternalFlowError::Driver`] when the driver failed, a store's error.
    pub async fn start_login(
        &self,
        provider: &ExternalAuthProviderConfig,
        driver: &dyn ExternalAuthProviderDriver,
        redirect_uri: &str,
        return_path: &str,
    ) -> Result<LoginStart, ExternalFlowError<H::Error>> {
        let started = driver.start_authorization(provider, redirect_uri).await?;
        let browser_secret = random_token();
        let (state, binding) = (
            StateHash::of(&started.state),
            BrowserBinding::of(&browser_secret),
        );
        let lifetime = FlowLifetime::from_secs(LOGIN_FLOW_SECS)?;
        let flows = &self.stores.flows;
        with_transaction_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            |Attempt { txn, .. }| {
                let new = NewLoginFlow {
                    state: &state,
                    binding: &binding,
                    provider: ProviderId::new(provider.id),
                    nonce: started.nonce.as_deref(),
                    pkce_verifier: started.pkce_verifier.as_deref(),
                    redirect_uri,
                    return_path,
                };
                Box::pin(async move {
                    flows
                        .insert_login_in(&txn.advance::<Flow>(), new, lifetime)
                        .await
                        .map_err(ExternalFlowError::Store)
                })
            },
            |error: &ExternalFlowError<H::Error>| error.is_retryable(|_| false),
        )
        .await?;
        Ok(LoginStart {
            authorization_url: started.authorization_url,
            browser_secret,
            cookie_max_age: COOKIE_MAX_AGE,
        })
    }

    /// Takes the callback of `state` in the browser that started it (one of `browser`'s
    /// cookies): consumes its login flow, once. `None` for an unknown, used or expired flow, or
    /// another browser's: "start again".
    ///
    /// # Errors
    ///
    /// A store's error.
    pub async fn begin_callback(
        &self,
        state: &str,
        browser: BrowserProofs<'_>,
    ) -> Result<Option<LoginCallback>, ExternalFlowError<H::Error>> {
        let state = StateHash::of(state);
        let flows = &self.stores.flows;
        let found = with_transaction_retrying(
            &AuthConnection::new(self.accounts.db()),
            &self.retry,
            |Attempt { txn, .. }| {
                let state = &state;
                Box::pin(async move {
                    let txn = txn.advance::<Flow>();
                    for binding in browser.bindings() {
                        if let Some(flow) = flows.consume_login_in(&txn, state, &binding).await? {
                            return Ok(Some(flow));
                        }
                    }
                    Ok::<_, ExternalFlowError<H::Error>>(None)
                })
            },
            |error: &ExternalFlowError<H::Error>| error.is_retryable(|_| false),
        )
        .await?;
        Ok(found.map(|flow| LoginCallback { flow }))
    }
}

/// A random 256-bit token, as lowercase hex: a browser secret or a pending flow's token.
pub(super) fn random_token() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill(&mut bytes);
    bytes
        .iter()
        .fold(String::with_capacity(64), |mut token, byte| {
            use std::fmt::Write as _;
            let _ = write!(token, "{byte:02x}");
            token
        })
}
