//! [`SignedIn`]: the permit to issue a session, which only the sign-in's second-factor step makes.

use crate::accounts::Held;
use crate::shared::stage;

/// A completed sign-in: the first factor and, where the account needs one, the second passed
/// under the account's lock in this transaction. Issue the session from [`Self::held`] in this
/// transaction. Only the second-factor step makes one.
///
/// ```compile_fail,E0277
/// # fn copied<T: Clone>(_: &T) {}
/// # fn signed_in(signed_in: aster_forge_auth::sign_in::SignedIn<'_>) {
/// copied(&signed_in);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "issue the session in this transaction"]
pub struct SignedIn<'t> {
    held: Held<'t, stage::Mfa>,
}

impl<'t> SignedIn<'t> {
    /// The permit for `held`: only the sign-in's second-factor step makes one.
    pub(crate) const fn new(held: Held<'t, stage::Mfa>) -> Self {
        Self { held }
    }

    /// The account's lock, at the `Mfa` stage, for the session's insert.
    #[must_use = "insert the session through the lock's transaction"]
    pub const fn held(&self) -> &Held<'t, stage::Mfa> {
        &self.held
    }

    /// The account's lock, to move on to later stages.
    pub fn into_held(self) -> Held<'t, stage::Mfa> {
        self.held
    }
}
