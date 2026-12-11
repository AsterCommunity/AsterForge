//! [`AccountStore::lock_session`]: the account's lock taken for a live session, the session's
//! row read again under it, as one [`HeldSession`].

use chrono::{DateTime, Utc};

use crate::accounts::lifecycle::SessionOrigin;
use crate::accounts::{Account, AccountStore, Held, Result};
use crate::stage::{NoAccount, Open};
use crate::{AuthTxn, SessionId};

use super::{RECENT_SIGN_IN, Recency, SessionKind};

/// The account's lock taken for a live session
/// ([`AccountStore::lock_session`](crate::accounts::AccountStore::lock_session)): the lock, and the
/// session whose row was found live under it, as one value, so the two can't belong to different
/// accounts. The witness a product's insert of anything that gives access (a passkey, an app
/// password, a share) takes, and what
/// [`Sessions::revoke_others_in`](super::Sessions::revoke_others_in)
/// and [`Sessions::sign_out_in`](super::Sessions::sign_out_in) act for. Only the kernel makes one,
/// and it can't leave the transaction's callback.
#[derive(Debug)]
#[must_use = "the account stays locked until the transaction ends"]
pub struct HeldSession<'t> {
    held: Held<'t>,
    session: SessionId,
    origin: SessionOrigin,
}

impl<'t> HeldSession<'t> {
    pub(super) const fn new(held: Held<'t>, session: SessionId, origin: SessionOrigin) -> Self {
        Self {
            held,
            session,
            origin,
        }
    }

    /// How the live session was opened, as its row says under the lock: only the session a
    /// password reset opened finishes the access review (`AccountFlows::finish_access_review`).
    #[must_use]
    pub const fn origin(&self) -> SessionOrigin {
        self.origin
    }

    /// The account's lock.
    #[must_use = "the lock is borrowed to act under it"]
    pub const fn held(&self) -> &Held<'t> {
        &self.held
    }

    /// The live session, of [`Self::held`]'s account.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    #[cfg(feature = "flows")]
    pub(crate) const fn held_mut(&mut self) -> &mut Held<'t> {
        &mut self.held
    }

    /// The lock alone, for a store method that takes it (a password change, a version bump).
    pub fn into_held(self) -> Held<'t> {
        self.held
    }
}

/// What [`AccountStore::lock_session`](crate::accounts::AccountStore::lock_session) decided.
#[derive(Debug)]
#[must_use]
pub enum SessionLock<'t> {
    /// The session is live (its row, read and locked under the account's lock), and recent if
    /// that was asked: the lock with the live session, which the product's inserts of anything
    /// that gives access take.
    Held(HeldSession<'t>),
    /// The session has ended, or the user signed in too long ago: ask them to sign in again.
    /// Nothing was written.
    SignInAgain,
}

impl AccountStore {
    /// Locks the account of a session, then the session's own row (`FOR UPDATE`), for something
    /// its user does. The session is judged under both: it is [`SessionLock::SignInAgain`] when
    /// it was revoked or expired, the account's sessions were ended, the account may no longer
    /// sign in, or the sign-in (the row's sign-in time) is not `recency`.
    ///
    /// `by` is the proof the operation asks for ([`SessionKind`]): a
    /// [`SessionProof`](super::SessionProof) for anything a signed-in user does, a
    /// [`PasswordChangeProof`](super::PasswordChangeProof) for changing the own password, an
    /// [`AccessReviewProof`](super::AccessReviewProof) for the access review. A restricted
    /// session makes only the last two.
    ///
    /// Insert everything that gives access in this transaction, through the
    /// [`HeldSession`](super::HeldSession): with [`Recency::Recent`] a passkey or an app password,
    /// with [`Recency::Any`] a share. A revoke of this session waits for the transaction, so the
    /// insert can't land after it.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn lock_session<'t, P: SessionKind>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &P,
        recency: Recency,
    ) -> Result<SessionLock<'t>> {
        let session = by.proven();
        let Some(held) = self
            .hold_signed_in(auth, session.account, session.session_version)
            .await?
        else {
            return Ok(SessionLock::SignInAgain);
        };
        let Some(row) = live_row(
            &held.auth().transaction(),
            held.account(),
            held.locked_at(),
            session,
        )
        .await?
        else {
            return Ok(SessionLock::SignInAgain);
        };
        if recency == Recency::Recent && !is_recent(row.signed_in_at, held.locked_at()) {
            return Ok(SessionLock::SignInAgain);
        }
        let origin = if row.opened_by_reset {
            SessionOrigin::PasswordReset
        } else {
            SessionOrigin::SignIn
        };
        Ok(SessionLock::Held(HeldSession::new(
            held,
            session.session.clone(),
            origin,
        )))
    }
}

#[cfg(feature = "flows")]
impl AccountStore {
    /// Whether the session `by` proves was signed in recently, read without a lock on the clock
    /// read without one: the check before work that costs the owner (a password checked against
    /// the sign-in backoff), so a stale or stolen session is told to sign in again for free. The
    /// lock judges it again ([`Self::lock_session`]).
    pub(crate) async fn signed_in_recently_unlocked<P: SessionKind>(
        &self,
        conn: &impl sea_orm::ConnectionTrait,
        by: &P,
    ) -> Result<bool> {
        use sea_orm::EntityTrait as _;
        let session = by.proven();
        let Some(row) = crate::accounts::entity::session::Entity::find_by_id(
            session.session.as_str().to_owned(),
        )
        .one(conn)
        .await?
        else {
            return Ok(false);
        };
        if row.account_id != session.account.get() || row.revoked_at.is_some() {
            return Ok(false);
        }
        let now = self
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .map_err(crate::accounts::AccountStoreError::Clock)?;
        Ok(is_recent(row.signed_in_at, now))
    }
}

/// The session row of `session`, locked after the account's lock, if it is a live browser
/// session of `account` at `now`: not revoked, not expired, of the account's current version. A
/// bearer session (a launcher's) never acts as one.
pub(crate) async fn live_row(
    txn: &impl aster_forge_db::transaction::InTransaction,
    account: &Account,
    now: DateTime<Utc>,
    session: &super::proof::ProvenSession,
) -> Result<Option<crate::accounts::entity::session::Model>> {
    let aster_forge_db::lock::LockedOne::Found(row) =
        super::rows::lock(txn, &session.session).await?
    else {
        return Ok(None);
    };
    let row = row.into_row();
    let browser =
        super::rows::credential_of(&row.kind) == Some(crate::sessions::SessionCredential::Browser);
    Ok((browser && super::rows::is_live(&row, account, now)).then_some(row))
}

/// Whether the sign-in lies within [`RECENT_SIGN_IN`] of `now`, either way: another instance's
/// clock may run ahead of this one's by as much, and a sign-in further in the future is not
/// recent. The window ends at `signed_in_at + RECENT_SIGN_IN` on this clock in every case, so a
/// sign-in stamped by a clock that runs ahead stays recent for up to twice `RECENT_SIGN_IN` of
/// real time.
pub(super) fn is_recent(signed_in_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(signed_in_at)
        .abs()
        .to_std()
        .is_ok_and(|age| age <= RECENT_SIGN_IN)
}
