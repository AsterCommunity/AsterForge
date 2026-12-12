//! [`AccountStore::lock_for_admin`]: the target of an administrative change and the account acting
//! on it, locked in ascending id order, the actor's session judged under its lock.

use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};

use crate::accounts::rows::DeletedRow;
use crate::accounts::{Account, AccountStore, AdminActor, AdminHeld, Held, Result};
use crate::accounts::{DeletedAdminHeld, DeletedHeld};
use crate::stage::{NoAccount, Open};
use crate::{AccountId, AuthTxn};

use super::lock::{is_recent, live_row};
use super::proof::ProvenSession;
use super::proof::sealed::Proven as _;
use super::{Recency, SessionProof};

/// Who administers an account: a signed-in administrator, or the server's own command line.
/// Whether the actor may make a change is the product's decision; the lock only proves who acts.
#[derive(Clone, Copy, Debug)]
pub enum Actor<'a> {
    /// A signed-in user, whose session is judged again under the lock.
    Session(&'a SessionProof),
    /// The command line on the server: access to the server's database is the authorization.
    Offline,
}

/// The actor judged and the target locked, by [`AccountStore::lock_with_actor`].
enum Judged<T> {
    SignInAgain,
    /// `target` is `None` when it is not there; `locked_at` is `None` when neither account was.
    Locked {
        target: Option<T>,
        actor: AdminActor,
        locked_at: Option<DateTime<Utc>>,
    },
}

/// What [`AccountStore::lock_deleted_for_admin`](crate::accounts::AccountStore::lock_deleted_for_admin)
/// found.
#[derive(Debug)]
#[must_use]
pub enum DeletedAdminLock<'t> {
    /// Both accounts, locked: the deleted target and the actor.
    Held(DeletedAdminHeld<'t>),
    /// The actor's session has ended, or the actor may no longer sign in. Nothing was written.
    SignInAgain,
    /// No deleted account has the target id. Nothing was written.
    NotDeleted,
}

/// What [`AccountStore::lock_for_admin`](crate::accounts::AccountStore::lock_for_admin) found.
#[derive(Debug)]
#[must_use]
pub enum AdminLock<'t> {
    /// Both accounts, locked.
    Held(AdminHeld<'t>),
    /// The actor's session has ended, or the actor may no longer sign in. Nothing was written.
    SignInAgain,
    /// No live account has the target id. Nothing was written.
    NotFound,
}

impl AccountStore {
    /// Locks the target of an administrative change and the account acting on it, in ascending id
    /// order (once when they are the same), as the first statements of the transaction, the
    /// product's earlier locks aside. The actor is judged under its lock: it is
    /// [`AdminLock::SignInAgain`] when [`Actor::Session`]'s sessions ended, the actor may no
    /// longer sign in, or its sign-in is not `recency` on the clock read after both locks
    /// ([`Actor::Offline`] has no sign-in and ignores it). A target that is not a live account is
    /// [`AdminLock::NotFound`]; a disabled one is held. Which changes ask for a recent sign-in is
    /// the caller's choice.
    ///
    /// On `MySQL` a lock on an id that does not exist takes a gap lock that holds back new
    /// accounts: end the transaction promptly on [`AdminLock::NotFound`].
    ///
    /// Every administrative write goes through the [`AdminHeld`] this returns; whether the actor
    /// may make the change is the product's decision, made on the rows it holds.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn lock_for_admin<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &Actor<'_>,
        target: AccountId,
        recency: Recency,
    ) -> Result<AdminLock<'t>> {
        let txn = auth.transaction();
        let judged = self
            .lock_with_actor(
                &txn,
                by,
                target,
                recency,
                |account| Some(account),
                async |id| crate::accounts::rows::lock(&txn, &self.clock, id).await,
            )
            .await?;
        Ok(match judged {
            Judged::SignInAgain => AdminLock::SignInAgain,
            Judged::Locked {
                target: Some(account),
                actor,
                locked_at: Some(locked_at),
            } => AdminLock::Held(AdminHeld::new(
                Held::new(auth.account_locked(target), account, locked_at),
                actor,
            )),
            Judged::Locked { .. } => AdminLock::NotFound,
        })
    }

    /// Locks a deleted account for an administrator, and the account acting on it, in ascending
    /// id order, judging the actor exactly as [`Self::lock_for_admin`] does: for the release of
    /// its name (`AccountFlows::release_deleted_name_in`). A live or unknown target is
    /// [`DeletedAdminLock::NotDeleted`]; a live one stays locked until the transaction ends (in
    /// the same order, so no cycle): end it promptly.
    ///
    /// # Errors
    ///
    /// As [`Self::lock_deleted`].
    pub async fn lock_deleted_for_admin<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &Actor<'_>,
        target: AccountId,
        recency: Recency,
    ) -> Result<DeletedAdminLock<'t>> {
        let txn = auth.transaction();
        let judged = self
            .lock_with_actor(
                &txn,
                by,
                target,
                recency,
                |_| None,
                async |id| {
                    Ok(
                        match crate::accounts::rows::lock_deleted(&txn, &self.clock, id).await? {
                            DeletedRow::Deleted(account, now) => Some((account, now)),
                            DeletedRow::Live | DeletedRow::Gone => None,
                        },
                    )
                },
            )
            .await?;
        Ok(match judged {
            Judged::SignInAgain => DeletedAdminLock::SignInAgain,
            Judged::Locked {
                target: Some(account),
                actor,
                locked_at: Some(locked_at),
            } => DeletedAdminLock::Held(DeletedAdminHeld::new(
                DeletedHeld::new(auth.account_locked(target), account, locked_at),
                actor,
            )),
            Judged::Locked { .. } => DeletedAdminLock::NotDeleted,
        })
    }

    /// Locks `target` (with `lock_target`) and the actor of `by` in ascending id order (once when
    /// they are the same: `as_actor` reads the target as its actor, a deleted one being none), and
    /// judges the actor's session under its lock on the clock read after both.
    async fn lock_with_actor<T>(
        &self,
        txn: &impl InTransaction,
        by: &Actor<'_>,
        target: AccountId,
        recency: Recency,
        as_actor: impl Fn(&T) -> Option<&Account>,
        lock_target: impl AsyncFnOnce(AccountId) -> Result<Option<(T, DateTime<Utc>)>>,
    ) -> Result<Judged<T>> {
        let session = match by {
            Actor::Session(proof) => Some(proof.proven()),
            Actor::Offline => None,
        };
        let lock_actor = async |id| crate::accounts::rows::lock(txn, &self.clock, id).await;
        let (target_row, actor_row) = match session.map(|session| session.account) {
            None => (lock_target(target).await?, None),
            Some(actor) if actor == target => (lock_target(target).await?, None),
            Some(actor) if actor < target => {
                let actor_row = lock_actor(actor).await?;
                (lock_target(target).await?, actor_row)
            }
            Some(actor) => {
                let target_row = lock_target(target).await?;
                (target_row, lock_actor(actor).await?)
            }
        };
        // The clock after both locks: the later of the two readings.
        let readings = [
            target_row.as_ref().map(|(_, read)| *read),
            actor_row.as_ref().map(|(_, read)| *read),
        ];
        let Some(locked_at) = readings.into_iter().flatten().max() else {
            // Neither account is there: an actor's ended session answers first.
            return Ok(match session {
                Some(_) => Judged::SignInAgain,
                None => Judged::Locked {
                    target: None,
                    actor: AdminActor::Offline,
                    locked_at: None,
                },
            });
        };
        let actor = match session {
            None => AdminActor::Offline,
            Some(session) => {
                let actor = match &actor_row {
                    Some((actor, _)) => Some(actor),
                    None if session.account == target => {
                        target_row.as_ref().and_then(|(row, _)| as_actor(row))
                    }
                    None => None,
                };
                let Some(actor) = actor else {
                    return Ok(Judged::SignInAgain);
                };
                if !session_holds(txn, actor, session, locked_at, recency).await? {
                    return Ok(Judged::SignInAgain);
                }
                AdminActor::Account(actor.id())
            }
        };
        Ok(Judged::Locked {
            target: target_row.map(|(row, _)| row),
            actor,
            locked_at: Some(locked_at),
        })
    }

    /// Locks the actor of an administrator's creation of an account
    /// (`AccountFlows::create_account_in`) as the first statement of the transaction, the
    /// product's earlier locks aside, and judges its session under the lock exactly as
    /// [`Self::lock_for_admin`] does, asking for `recency`. [`Actor::Offline`] locks nothing.
    ///
    /// The witness stays at `Open`, `NoAccount` for the creation's claim and insert
    /// (`AccountStore::create_row`), which therefore run with this one account locked. The new
    /// account's id is not compared with the actor's: it is usually higher, but a lagging
    /// `PostgreSQL` sequence or the insert's retry with new keys can make it lower. That order does
    /// not matter: the new row is this transaction's own insert, which no other transaction can
    /// hold before it commits, so the creation never waits for it. What the creation does wait for
    /// under this lock is outside the lock order: the new name's hold, and after a refused insert
    /// a shared lock on the account that has the name or the address, which may have a lower id
    /// and be held by a transaction that waits for this one (`lock_for_admin` over both, say).
    /// The database breaks such a cycle and one side fails with a retryable error ("Waits outside
    /// the order" on [`AuthTxn`]).
    pub(crate) async fn lock_actor_in(
        &self,
        auth: &AuthTxn<'_, Open, NoAccount>,
        by: &Actor<'_>,
        recency: Recency,
    ) -> Result<ActorLock> {
        let Actor::Session(proof) = by else {
            return Ok(ActorLock::Locked(AdminActor::Offline));
        };
        let session = proof.proven();
        let txn = auth.transaction();
        let Some((actor, locked_at)) =
            crate::accounts::rows::lock(&txn, &self.clock, session.account).await?
        else {
            return Ok(ActorLock::SignInAgain);
        };
        Ok(
            if session_holds(&txn, &actor, session, locked_at, recency).await? {
                ActorLock::Locked(AdminActor::Account(actor.id()))
            } else {
                ActorLock::SignInAgain
            },
        )
    }
}

/// What [`AccountStore::lock_actor_in`] found.
pub(crate) enum ActorLock {
    /// The actor, locked ([`AdminActor::Offline`] for [`Actor::Offline`], which locks nothing).
    Locked(AdminActor),
    /// The actor's session has ended, is not as recent as asked, or the actor may no longer sign
    /// in.
    SignInAgain,
}

/// Whether `actor`, locked, still has the session `session` names, signed in as `recency` asks,
/// on the clock read after the account locks (`locked_at`).
async fn session_holds(
    txn: &impl InTransaction,
    actor: &Account,
    session: &ProvenSession,
    locked_at: DateTime<Utc>,
    recency: Recency,
) -> Result<bool> {
    if actor.session_version() != session.session_version {
        return Ok(false);
    }
    // The actor's session row, after the account locks.
    let Some(row) = live_row(txn, actor, locked_at, session).await? else {
        return Ok(false);
    };
    Ok(match recency {
        Recency::Any => true,
        Recency::Recent => is_recent(row.signed_in_at, locked_at),
    })
}
