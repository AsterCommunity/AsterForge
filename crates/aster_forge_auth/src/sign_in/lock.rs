//! The sign-in locks of [`AccountStore`]: a first factor, a pending sign-in continued from its
//! token, and a confirmation in place, each under the account's lock.

use crate::AuthTxn;
use crate::accounts::lifecycle::SessionOrigin;
use crate::accounts::{AccountStore, Result};
use crate::sessions::proof::sealed::Proven as _;
use crate::sessions::{PendingLookup, SessionProof, live_row};
use crate::stage::{self, NoAccount, Open};

use super::{Continued, FirstFactor, InPlace, NewSession, PendingSignIn};

/// What [`AccountStore::lock_first_factor`](crate::accounts::AccountStore::lock_first_factor)
/// decided.
#[derive(Debug)]
#[must_use]
pub enum SignInLock<'t> {
    /// The factor still counts: the sign-in waits for the second-factor step in this
    /// transaction, which alone completes it.
    Pending(PendingSignIn<'t>),
    /// The account is gone, disabled or awaiting activation, or its sessions were ended
    /// after the factor passed. Nothing was written.
    Refused,
}

/// What [`AccountStore::continue_sign_in`](crate::accounts::AccountStore::continue_sign_in)
/// decided.
#[derive(Debug)]
#[must_use]
pub enum ContinuedLock<'t> {
    /// The pending sign-in is current: it waits for its second factor in this transaction, at the
    /// `Flow` stage, with its row locked.
    Pending(PendingSignIn<'t, stage::Flow, Continued>),
    /// The token is unknown or used, the sign-in expired, the account's sessions were ended since
    /// the first factor passed, or it may no longer sign in: sign in again. Nothing was written.
    SignInAgain,
}

/// What [`AccountStore::reverify`](crate::accounts::AccountStore::reverify) decided.
#[derive(Debug)]
#[must_use]
pub enum ReverifyLock<'t> {
    /// The first factor still counts for this live session: the confirmation waits for the
    /// second-factor step in this transaction, which alone completes it into a
    /// [`Reverified`](super::Reverified).
    Pending(PendingSignIn<'t, stage::Account, InPlace>),
    /// The session has ended, the account may no longer sign in, the factor passed before its
    /// sessions were ended, or it is another account's: ask them to sign in. Nothing was written.
    SignInAgain,
}

impl AccountStore {
    /// Locks the account a first factor passed for, to sign it in in this transaction. It is
    /// [`SignInLock::Refused`] when the account may not sign in, or its session version moved
    /// since the factor passed; otherwise [`SignInLock::Pending`], which signs nobody in until the
    /// second-factor step completes it in this transaction ([`PendingSignIn`]).
    ///
    /// A product that answers "activate your account first" reads
    /// [`Account::standing`](crate::accounts::Account::standing) before this.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn lock_first_factor<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &FirstFactor,
    ) -> Result<SignInLock<'t>> {
        Ok(
            match self
                .hold_signed_in(auth, by.account, by.session_version)
                .await?
            {
                Some(held) => SignInLock::Pending(PendingSignIn::new(
                    held,
                    NewSession::new(by.factors, by.origin),
                )),
                None => SignInLock::Refused,
            },
        )
    }

    /// Continues the pending sign-in `found`
    /// ([`Sessions::find_pending`](crate::sessions::Sessions::find_pending),
    /// on the connection before this transaction), to complete it in this transaction with the
    /// second factor. The account's lock is the first statement; then the row is locked by its key
    /// at the `Flow` stage and checked again (the token, the account, the version, the expiry). It
    /// is [`ContinuedLock::SignInAgain`] when:
    ///
    /// - the row is gone: completed by another request (a token signs in once), dropped as the
    ///   oldest beyond [`PENDING_SIGN_INS_KEPT`](crate::sessions::PENDING_SIGN_INS_KEPT), or
    ///   cleaned;
    /// - it expired ([`PENDING_SIGN_IN_LIFETIME`](crate::sessions::PENDING_SIGN_IN_LIFETIME));
    /// - the account's session version moved since the first factor passed (a password change,
    ///   "sign out everywhere");
    /// - the account may no longer sign in.
    ///
    /// In the last three the row can never complete, so it is deleted in this transaction, with
    /// the product's extras: commit, and the token then finds nothing.
    ///
    /// Read the product's extras of the sign-in (by [`PendingSignIn::pending_id`]) at the `Flow`
    /// stage, then hand the code to the second-factor step (`MfaStore::second_factor_in`, feature
    /// `mfa`). Completing deletes the row; a wrong code or a spent budget leaves it for another
    /// try.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn continue_sign_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        found: &PendingLookup,
    ) -> Result<ContinuedLock<'t>> {
        let Some(held) = self.hold(auth, found.account).await? else {
            return Ok(ContinuedLock::SignInAgain);
        };
        let held = held.advance::<stage::Flow>();
        let txn = held.auth().transaction();
        let aster_forge_db::lock::LockedOne::Found(row) =
            crate::sessions::pending::lock(&txn, &found.id).await?
        else {
            return Ok(ContinuedLock::SignInAgain);
        };
        let row = row.into_row();
        if row.token_hash != found.token_hash || row.account_id != held.account().id().get() {
            return Ok(ContinuedLock::SignInAgain);
        }
        let account = held.account();
        let current = account.may_sign_in()
            && u64::try_from(row.session_version).ok() == Some(account.session_version().value())
            && held.locked_at() < row.expires_at;
        if !current {
            // It can never complete: gone now, with the product's extras, not at its expiry.
            crate::sessions::pending::delete(&txn, &row.id).await?;
            return Ok(ContinuedLock::SignInAgain);
        }
        let origin = if row.opened_by_reset {
            SessionOrigin::PasswordReset
        } else {
            SessionOrigin::SignIn
        };
        Ok(ContinuedLock::Pending(PendingSignIn::new(
            held,
            Continued::new(row.id, origin),
        )))
    }

    /// "Confirm it's you" in a live session: the user is to prove again who they are, and the
    /// session is to count as just signed in. It is [`ReverifyLock::Pending`] when, under the
    /// account's lock, the session is live (its version is current and the account may sign in);
    /// else [`ReverifyLock::SignInAgain`], with nothing written.
    ///
    /// The pending confirmation is completed by the second-factor step in this transaction
    /// (`MfaStore::second_factor_in`, or
    /// [`NoSecondFactors::sign_in`](super::NoSecondFactors::sign_in)) with what the user gave, a
    /// [`ReverifyInput`](super::ReverifyInput): the live session already counts as one factor, so
    /// an account with TOTP confirms with its code alone (or a passkey with user verification),
    /// and one without confirms with a password or a passkey. Only that step gives the
    /// [`Reverified`](super::Reverified), and it writes this session's sign-in time itself; the
    /// session version does not move, so no session ends. Then the product repeats the action
    /// that asked for a recent sign-in.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn reverify<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        session: &SessionProof,
    ) -> Result<ReverifyLock<'t>> {
        let session = session.proven();
        let Some(held) = self
            .hold_signed_in(auth, session.account, session.session_version)
            .await?
        else {
            aster_forge_logging::debug!(reason = "session", "reverify refused");
            return Ok(ReverifyLock::SignInAgain);
        };
        // The session's own row, locked for the sign-in time the confirmation writes.
        if live_row(
            &held.auth().transaction(),
            held.account(),
            held.locked_at(),
            session,
        )
        .await?
        .is_none()
        {
            aster_forge_logging::debug!(reason = "session", "reverify refused");
            return Ok(ReverifyLock::SignInAgain);
        }
        Ok(ReverifyLock::Pending(PendingSignIn::new(
            held,
            InPlace::new(session.session.clone()),
        )))
    }
}
