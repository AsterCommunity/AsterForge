//! Starting a sign-in through a provider and taking its callback: [`ExternalFlows::start_login`],
//! [`ExternalFlows::begin_callback`].

use std::time::Duration;

use crate::AuthConnection;
use crate::cookies::{Answered, CookieHeaders, CookieIntent, CookieKind, FoundCookie};
use crate::stage::Flow;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use rand::RngExt as _;

use super::{ExternalFlowError, ExternalFlows, ExternalHooks};
use crate::external::store::ProviderId;
use crate::external::store::flows::{
    BrowserBinding, FlowLifetime, LoginFlow, NewLoginFlow, StateHash,
};
use aster_forge_external_auth::flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback};
use aster_forge_external_auth::provider::{ExternalAuthProviderConfig, ExternalAuthProviderDriver};

/// How long a login flow waits for its callback: 10 minutes.
pub(super) const LOGIN_FLOW_SECS: u32 = 600;

/// How long the browser's sign-in cookie must live: the login flow's wait for its callback, then
/// the longest a pending sign-in lives after that callback, during which the mail step, its mailed
/// link and the link page check the same cookie: 70 minutes.
const BROWSER_PROOF_SECS: u32 = LOGIN_FLOW_SECS.saturating_add(super::mail_step::STEP_CAP_SECS);

/// How long the external sign-in cookie lives (`EXTERNAL_SIGN_IN`).
pub(super) const COOKIE_MAX_AGE: Duration = Duration::from_secs(widen(BROWSER_PROOF_SECS));

/// `secs` as a `u64`, in a constant (`u64::from` is not `const`; u32 to u64 loses nothing).
const fn widen(secs: u32) -> u64 {
    secs as u64
}

/// The external sign-in's browser cookie: one per sign-in started, living
/// [`COOKIE_MAX_AGE`].
pub(super) const EXTERNAL_SIGN_IN: CookieKind = CookieKind::new("external-sign-in", COOKIE_MAX_AGE);

/// A started sign-in: send the browser to `authorization_url`, with the cookie
/// [`ExternalFlows::start_login`] answered with ([`Answered::cookies`]), which only this browser
/// carries back.
pub struct LoginStart {
    /// Where to send the browser. It carries the state, the nonce and the PKCE challenge: never
    /// log it (`Debug` leaves it out).
    pub authorization_url: String,
}

impl std::fmt::Debug for LoginStart {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LoginStart").finish_non_exhaustive()
    }
}

/// The external sign-in cookies a request carried, the last eight in the request's order: one per
/// sign-in the browser started.
pub(super) struct BrowserProofs<'a>(Vec<FoundCookie<'a>>);

impl<'a> BrowserProofs<'a> {
    /// The external sign-in cookies of `cookies`.
    pub(super) fn read(cookies: CookieHeaders<'a>) -> Self {
        Self(cookies.of(EXTERNAL_SIGN_IN))
    }

    /// Each cookie's binding, in order.
    pub(super) fn bindings(&self) -> impl Iterator<Item = BrowserBinding> + '_ {
        self.0.iter().map(|found| BrowserBinding::of(found.value()))
    }

    /// The intent that clears the cookie bound to `binding`, when the request carried it: a
    /// sign-in ended (signed in, refused or spent), and its cookie is of no more use.
    pub(super) fn clear_of(&self, binding: &BrowserBinding) -> Vec<CookieIntent> {
        self.0
            .iter()
            .filter(|found| BrowserBinding::of(found.value()) == *binding)
            .map(FoundCookie::clear)
            .collect()
    }
}

/// A callback whose login flow was consumed in the browser that started it: exchange its code with
/// the driver ([`Self::exchange`]), with no transaction open, then
/// [`ExternalFlows::finish_callback`].
#[derive(Debug)]
pub struct LoginCallback {
    pub(super) flow: LoginFlow,
    /// The intents that clear the cookie the callback was taken with, for an answer that ends the
    /// sign-in.
    pub(super) clear: Vec<CookieIntent>,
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
    /// browser cookie that binds the sign-in to this browser (`__Host-`, 70 minutes: the callback
    /// and every pending step after it), in [`Answered::cookies`].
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
    ) -> Result<Answered<LoginStart>, ExternalFlowError<H::Error>> {
        let started = driver.start_authorization(provider, redirect_uri).await?;
        self.record_start(
            ProviderId::new(provider.id),
            started,
            redirect_uri,
            return_path,
        )
        .await
    }

    /// The driver's `started` authorization, recorded: the login flow, and the browser cookie
    /// that binds it to this browser ([`Self::start_login`] without its driver).
    pub(super) async fn record_start(
        &self,
        provider: ProviderId,
        started: ExternalAuthAuthorizationStart,
        redirect_uri: &str,
        return_path: &str,
    ) -> Result<Answered<LoginStart>, ExternalFlowError<H::Error>> {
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
                    provider,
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
        let cookie = EXTERNAL_SIGN_IN.set(&random_suffix(), &browser_secret);
        Ok(Answered::new(
            LoginStart {
                authorization_url: started.authorization_url,
            },
            vec![cookie],
        ))
    }

    /// Takes the callback of `state` in the browser that started it (one of its sign-in cookies
    /// among `cookies`, the request's `Cookie` headers): consumes its login flow, once. `None` for
    /// an unknown, used or expired flow, or another browser's: "start again", clearing this
    /// browser's cookie of that flow when its row is still stored (used or expired); a row
    /// already removed leaves the cookie to its `Max-Age`.
    ///
    /// # Errors
    ///
    /// A store's error.
    pub async fn begin_callback(
        &self,
        state: &str,
        cookies: CookieHeaders<'_>,
    ) -> Result<Answered<Option<LoginCallback>>, ExternalFlowError<H::Error>> {
        let browser = &BrowserProofs::read(cookies);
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
        if let Some(flow) = found {
            return Ok(Answered::new(
                Some(LoginCallback {
                    clear: browser.clear_of(flow.binding()),
                    flow,
                }),
                Vec::new(),
            ));
        }
        // Nothing taken, nothing written: clear the cookie of a flow that is over.
        for binding in browser.bindings() {
            if flows.login_ended(&state, &binding).await? {
                return Ok(Answered::new(None, browser.clear_of(&binding)));
            }
        }
        Ok(Answered::new(None, Vec::new()))
    }
}

/// A random 64-bit cookie name suffix, as lowercase hex: one cookie per sign-in.
fn random_suffix() -> String {
    let mut bytes = [0_u8; 8];
    rand::rng().fill(&mut bytes);
    aster_forge_crypto::bytes_to_hex(&bytes)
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
