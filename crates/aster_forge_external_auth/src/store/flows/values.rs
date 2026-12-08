//! The keys and lifetimes of the flow tables. The `state`, the browser secret and the pending
//! flow token are stored only as their SHA-256 hashes (lowercase hex), computed here. The nonce
//! and PKCE verifier are stored as they are: the callback needs them back.

use super::super::{ExternalAuthField, ExternalAuthFieldProblem, Result, invalid};

/// The hash of a sign-in's `state` (SHA-256, lowercase hex): a login flow's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StateHash(String);

impl StateHash {
    /// The hash of the `state` the provider returned.
    pub(crate) fn of(state: &str) -> Self {
        Self(aster_forge_crypto::TokenHash::of(state).into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The hash of the browser secret a sign-in started with: every later step must come from the
/// same browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrowserBinding(String);

impl BrowserBinding {
    /// The hash of the browser secret from the request's cookie.
    pub(crate) fn of(browser_secret: &str) -> Self {
        Self(aster_forge_crypto::TokenHash::of(browser_secret).into())
    }

    pub(crate) const fn stored(hash: String) -> Self {
        Self(hash)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The hash of a pending flow's token: a pending flow's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FlowHash(String);

impl FlowHash {
    /// The hash of the flow token the browser holds.
    pub(crate) fn of(flow_token: &str) -> Self {
        Self(aster_forge_crypto::TokenHash::of(flow_token).into())
    }

    pub(crate) const fn stored(hash: String) -> Self {
        Self(hash)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A flow's lifetime in whole seconds, at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlowLifetime(u32);

impl FlowLifetime {
    /// `seconds`, refused when zero.
    pub(crate) fn from_secs(seconds: u32) -> Result<Self> {
        if seconds == 0 {
            return Err(invalid(
                ExternalAuthField::Lifetime,
                ExternalAuthFieldProblem::NotPositive,
            ));
        }
        Ok(Self(seconds))
    }

    pub(crate) const fn as_secs(self) -> u32 {
        self.0
    }
}
