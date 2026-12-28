//! Freeing the names of registrations that never activated, removing their accounts with them:
//! [`AccountFlows::delete_unactivated`] (47, 2026-12-09).

use std::num::NonZeroU32;

use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_effects_retrying};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_mail::MailOutboxWake;

use super::error::FlowError;
use super::execute::Executed;
use super::hooks::AccountHooks;
use super::{AccountFlows, Inner};
use crate::accounts::lifecycle::{
    self, Decision, Event, Holder, Live, Need, Reason, Refusal, State,
};
use crate::accounts::{AccountLock, AccountStoreError, ExpiredHold};
use crate::stage::{NoAccount, Open};
use crate::{AccountId, AuthConnection, AuthTxn};

/// At most this many passes of `limit` placeholders a run deletes.
const PLACEHOLDER_PASSES: u32 = 64;

/// What [`AccountFlows::delete_unactivated`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    /// Expired holds released without an account to remove: those of registrations with a
    /// taken address (their name is free), and those of accounts activated since (the account
    /// keeps the name). `limit` counts these and [`Self::accounts`] together.
    pub holds: u64,
    /// Accounts that never activated within their registration window, removed with their
    /// name's hold.
    pub accounts: u64,
    /// Placeholders deleted: rows that held no name.
    pub placeholders: u64,
    /// Accounts the product's hook kept (something was granted to them), with their name's hold.
    /// A kept account stays at the front of the order and is asked about again on every run, as
    /// long as it awaits activation; an administrator activates or deletes it.
    pub kept: u64,
    /// Accounts whose removal failed and was skipped, with their name's hold: the product's hook
    /// failed, or the database refused the account row's delete with an integrity error. Each is
    /// logged at WARN and tried again by the next run.
    pub skipped: u64,
}

impl Removed {
    /// The holds the run released, with or without an account: the count `limit` bounds.
    pub(crate) const fn freed(&self) -> u64 {
        self.holds.saturating_add(self.accounts)
    }
}

/// Where a release is, for the WARN of one cut by the deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Stage {
    /// Locking and judging the hold.
    Hold,
    /// Waiting for the account's lock.
    Account,
    /// The product's `remove_unactivated_in`.
    Product,
    /// Forge's own rows and the account row, then the commit.
    Forge,
}

impl Stage {
    const ALL: [Self; 4] = [Self::Hold, Self::Account, Self::Product, Self::Forge];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Account => "account",
            Self::Product => "product",
            Self::Forge => "forge",
        }
    }
}

/// The stage a release reached, shared with the deadline that may cut it.
struct Progress(std::sync::atomic::AtomicU8);

impl Progress {
    const fn new() -> Self {
        Self(std::sync::atomic::AtomicU8::new(Stage::Hold as u8))
    }

    fn reach(&self, stage: Stage) {
        self.0
            .store(stage as u8, std::sync::atomic::Ordering::Relaxed);
    }

    fn stage(&self) -> Stage {
        Stage::ALL
            .get(usize::from(
                self.0.load(std::sync::atomic::Ordering::Relaxed),
            ))
            .copied()
            .unwrap_or(Stage::Hold)
    }
}

/// How the release of one expired hold ended, committed.
enum Outcome {
    /// The hold is deleted; no account was removed.
    Released,
    /// The account that never activated is removed, and its name's hold deleted.
    Removed,
    /// A registration holds the hold's row (`SKIP LOCKED`), the hold changed since it was read,
    /// or the account went: left for a later run, and nothing was written.
    Skipped,
}

/// Why one release's transaction rolls back.
#[derive(Debug)]
enum Abort<E> {
    /// The product's hook keeps the account: nothing of the transaction commits, what the hook
    /// wrote and the hold's delete included.
    Kept,
    /// The account row was gone under the lock: nothing commits.
    Gone,
    /// The account's removal failed in a way that keeps this one account and goes on with the
    /// run: the product's hook failed, or the database refused the account row's delete with an
    /// integrity error (a key into the account table the product left, a product trigger that
    /// refuses it). Nothing commits.
    Skip(AccountId, FlowError<E>),
    /// Anything else: the run ends.
    Failed(FlowError<E>),
}

impl<E> From<DbError> for Abort<E> {
    fn from(error: DbError) -> Self {
        Self::Failed(FlowError::Database(error))
    }
}

impl<E> From<FlowError<E>> for Abort<E> {
    fn from(error: FlowError<E>) -> Self {
        Self::Failed(error)
    }
}

impl<E> std::fmt::Display for Abort<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Kept => "the product keeps the account",
            Self::Gone => "the account row is gone",
            Self::Skip(..) => "the account's removal failed: skipped",
            Self::Failed(_) => "the release failed",
        })
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Removes what a registration leaves when it is never activated, once its registration
    /// window (the policy's [`RegistrationWindow`](super::RegistrationWindow) at the
    /// registration) has ended: the hold on its name and, with a free address, the
    /// account. Run it periodically, as the products' one registration upkeep. Imported accounts
    /// have no window and are never removed this way.
    ///
    /// A registration holds its name until its window ends, whether its address was free (the
    /// account and a hold) or taken (a hold only), and the hold's end is the window's end, the
    /// same value both ways. This run is the one way a held name is freed: it reads the holds
    /// expired at its start in the order `(held_until, username)`, page after page, and releases
    /// each in its own transaction, until `limit` names are freed or none is left. So any limit,
    /// backlog or interruption cuts the order at one place, and a name is freed in the same run
    /// whichever way it was registered.
    ///
    /// Releasing one name, in one transaction:
    ///
    /// 1. The hold is locked unless another transaction holds it (`SKIP LOCKED`: only a
    ///    registration claiming the name does, and it answers "username taken" either way), and
    ///    judged again under the lock (still as read, expired by the clock read after the lock).
    /// 2. The live account with the name, if any, is locked, waiting for a transaction that holds
    ///    it (an activation, a delivery, an administrator). Skipping it would let the account's
    ///    owner, a prober, delay the release of a free address's name past that of a taken one
    ///    by holding the account; waiting releases both in the same run. A few paths claim a
    ///    name while holding an account (an administrator's creation and rename, the external
    ///    sign-in's next name: "Waits outside the order" on [`AuthTxn`] lists them). When the
    ///    name is that of an account they hold, they meet this release in a cycle, which the
    ///    database breaks: the side it picks fails with a retryable deadlock. This release
    ///    retries it within the deadline below. A retry that finds the hold held skips it;
    ///    retries that run out end the run, as any error does: either way the hold stays, and the
    ///    next run reads it again and releases it. The whole release ends within the policy's
    ///    [`DeliveryDeadline`](super::DeliveryDeadline): past it, the wait is cancelled on the
    ///    server and the run ends with `DbError::PastDeadline` (one WARN naming the stage), the
    ///    names after this one waiting for the next run. That ending must not depend on the
    ///    account's owner either, so no path a registrant reaches holds the lock of an account
    ///    past its window: every flow's delivery refuses it before the lock, an activation link
    ///    ends with the window and is refused before the lock, and sign-in never finds an account
    ///    awaiting activation.
    ///    The account is judged again under the lock.
    /// 3. An account still awaiting activation whose window has ended is removed: the product
    ///    removes its rows ([`AccountHooks::remove_unactivated_in`], which may keep the account:
    ///    the transaction then rolls back, hold included), then Forge deletes its allowance slots,
    ///    its links and the account row itself, for good. An account activated since keeps the
    ///    name and only the hold goes.
    /// 4. The hold is deleted: the username, and the address of a removed account, are free
    ///    from the commit on.
    ///
    /// An account that never activated has never signed in (it cannot), so it has no session and
    /// no second factor. Before the names, the run deletes the placeholders every creation of an
    /// account without a window leaves (rows that hold nothing; `64 * limit` at most).
    ///
    /// A release whose product hook fails, or whose account row's delete the database refuses
    /// with an integrity error (a key into the account table the product left, or a product
    /// trigger that raises one: `SQLite` reports a `RESTRICT` key as a trigger error), rolls back
    /// and is counted in [`Removed::skipped`] with a WARN; that account and its name stay, the
    /// next run tries again, and this run goes on. Every other error ends the run: a failure of
    /// the database or of one of Forge's own stores (deleting the allowance slots or the links,
    /// reading or locking a hold or an account, the clock), and a trigger that raises another
    /// class (`PostgreSQL`'s plain `RAISE EXCEPTION`, `P0001`).
    ///
    /// # Errors
    ///
    /// Those that end the run, as [`FlowError`]; what was released before stays released.
    pub async fn delete_unactivated(
        &self,
        limit: NonZeroU32,
    ) -> Result<Removed, FlowError<H::Error>> {
        let inner = &self.inner;
        let mut removed = Removed::default();
        // Each release ends within the policy's delivery deadline: past it, the statement in
        // flight (the wait for the account's lock, say) is cancelled on the server and the run
        // ends with `DbError::PastDeadline`.
        let retry = inner.policy().delivery_retry();
        let now = inner.accounts.removal_time()?;
        for _ in 0..PLACEHOLDER_PASSES {
            let deleted = inner.accounts.delete_placeholders(limit).await?;
            removed.placeholders = removed.placeholders.saturating_add(deleted);
            if deleted < u64::from(limit.get()) {
                break;
            }
        }
        let limit = u64::from(limit.get());
        let mut after = None;
        'pages: while removed.freed() < limit {
            let holds = inner
                .accounts
                .expired_holds(now, after.as_ref(), limit)
                .await?;
            aster_forge_db::pause_point!("unactivated.selected");
            let Some(last) = holds.last().cloned() else {
                break;
            };
            for hold in &holds {
                let progress = Progress::new();
                match inner.release_one(hold, &retry, &progress).await {
                    Ok(Outcome::Released) => removed.holds = removed.holds.saturating_add(1),
                    Ok(Outcome::Removed) => removed.accounts = removed.accounts.saturating_add(1),
                    Ok(Outcome::Skipped) | Err(Abort::Gone) => {}
                    Err(Abort::Kept) => removed.kept = removed.kept.saturating_add(1),
                    Err(Abort::Skip(account, error)) => {
                        removed.skipped = removed.skipped.saturating_add(1);
                        skipped(account, &error);
                    }
                    Err(Abort::Failed(error)) => {
                        if let FlowError::Database(DbError::PastDeadline { deadline, .. }) = &error
                        {
                            aster_forge_logging::warn!(
                                stage = progress.stage().as_str(),
                                deadline_ms =
                                    u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
                                "the removal of unactivated registrations passed its deadline and \
                                 ends; the next run goes on"
                            );
                        }
                        return Err(error);
                    }
                }
                if removed.freed() == limit {
                    break 'pages;
                }
            }
            after = Some(last);
        }
        if removed.skipped > 0 {
            aster_forge_logging::warn!(
                holds = removed.holds,
                accounts = removed.accounts,
                placeholders = removed.placeholders,
                kept = removed.kept,
                skipped = removed.skipped,
                "unactivated registrations removed, some skipped"
            );
        } else {
            aster_forge_logging::debug!(
                holds = removed.holds,
                accounts = removed.accounts,
                placeholders = removed.placeholders,
                kept = removed.kept,
                "unactivated registrations removed"
            );
        }
        Ok(removed)
    }
}

/// Whether the account row's delete failed on an integrity constraint: the database refusing the
/// removal of that one row (a `RESTRICT` or `NO ACTION` key into the account table the product
/// left, a product trigger that raises an integrity error on its delete; `SQLite` reports a
/// `RESTRICT` key as a trigger error, which the code classifies alike). That keeps the account,
/// as the product's hook may; it is not a fault, so the run goes on. Every other class (the
/// connection, a lock, a timeout) ends the run.
fn refused(error: &AccountStoreError) -> bool {
    matches!(
        error,
        AccountStoreError::Database(error)
            if error
                .database_error_kind()
                .is_some_and(DatabaseErrorKind::is_integrity_constraint)
    )
}

/// Logs an account whose removal failed and was skipped.
fn skipped<E: std::error::Error + 'static>(account: AccountId, error: &FlowError<E>) {
    aster_forge_logging::warn!(
        account = account.get(),
        error = error as &dyn std::error::Error,
        "the removal of an account that never activated failed: skipped"
    );
}

impl<H: AccountHooks> Inner<H> {
    /// Releases the expired `hold` in its own transaction, retried on a deadlock, within the
    /// deadline `retry` carries.
    async fn release_one(
        &self,
        hold: &ExpiredHold,
        retry: &RetryConfig,
        progress: &Progress,
    ) -> Result<Outcome, Abort<H::Error>> {
        with_transaction_effects_retrying(
            &AuthConnection::new(self.db()),
            retry,
            || MailOutboxWake::new(self.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| Box::pin(self.release_in(txn, hold, progress, effects)),
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) | Abort::Skip(_, error) => {
                    error.is_retryable(|hook| self.hooks.is_retryable(hook))
                }
                Abort::Kept | Abort::Gone => false,
            },
        )
        .await
    }

    async fn release_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        hold: &ExpiredHold,
        progress: &Progress,
        wake: &mut MailOutboxWake,
    ) -> Result<Outcome, Abort<H::Error>> {
        let accounts = |error| FlowError::Accounts(error);
        progress.reach(Stage::Hold);
        let Some(named) = self
            .accounts
            .lock_expired_hold(&auth, hold)
            .await
            .map_err(accounts)?
        else {
            return Ok(Outcome::Skipped);
        };
        let event = |holder| Event::RemoveUnactivated {
            holder,
            remove: None,
        };
        let Some(id) = named else {
            let Decision::Next(transition) =
                lifecycle::next(State::Absent, &mut event(Holder::None))
            else {
                return Err(Abort::Failed(FlowError::LifecycleMismatch));
            };
            self.execute_unheld_in(&auth, &hold.username, &transition)
                .await
                .map_err(Abort::Failed)?;
            return Ok(Outcome::Released);
        };
        // Waits for an activation, a delivery or an administrator that holds the account, so the
        // name is released in this run, never later than a taken address's would be. A path that
        // claims this very name under that account's lock closes a cycle ("Waits outside the
        // order" on `AuthTxn` lists them): the database breaks it, and a lost release retries or
        // is left to the next run (see `delete_unactivated`).
        progress.reach(Stage::Account);
        let AccountLock::Held(locked) = self.accounts.lock(auth, id).await.map_err(accounts)?
        else {
            // Deleted since the read: the account the name named is gone.
            return match lifecycle::next(State::Absent, &mut event(Holder::Named)) {
                Decision::Refused(_) => Ok(Outcome::Skipped),
                Decision::Next(_) | Decision::Need(_) => {
                    Err(Abort::Failed(FlowError::LifecycleMismatch))
                }
            };
        };
        aster_forge_db::pause_point!("unactivated.locked");
        let holder = if locked.account().username() == hold.username {
            Holder::Named
        } else {
            Holder::Renamed
        };
        let state = State::Live(Live::of(locked.account(), locked.locked_at()));
        let mut event = event(holder);
        let transition = loop {
            match lifecycle::next(state, &mut event) {
                Decision::Need(Need::RemoveUnactivated(ask)) => {
                    progress.reach(Stage::Product);
                    let account = locked.account().clone();
                    ask.answer(
                        self.hooks
                            .remove_unactivated_in(locked.auth().transaction(), &account)
                            .await
                            .map_err(|error| Abort::Skip(id, FlowError::Hook(error)))?,
                    );
                }
                Decision::Next(transition) => break transition,
                Decision::Refused(Refusal {
                    reason: Reason::Kept,
                    ..
                }) => return Err(Abort::Kept),
                Decision::Refused(_) => return Ok(Outcome::Skipped),
                Decision::Need(_) => return Err(Abort::Failed(FlowError::LifecycleMismatch)),
            }
        };
        let removal = matches!(transition.state, State::Absent);
        if removal {
            progress.reach(Stage::Forge);
        }
        match self.execute_in(locked, None, transition, None, wake).await {
            Ok(Executed::Removed) => Ok(Outcome::Removed),
            Ok(Executed::Gone) => Err(Abort::Gone),
            Ok(Executed::Kept { .. }) => Ok(Outcome::Released),
            Ok(Executed::Deleted(_) | Executed::LinkGone) => {
                Err(Abort::Failed(FlowError::LifecycleMismatch))
            }
            Err(FlowError::Accounts(error)) if removal && refused(&error) => {
                Err(Abort::Skip(id, FlowError::Accounts(error)))
            }
            Err(error) => Err(Abort::Failed(error)),
        }
    }
}
