//! Administration (design §3.7): every administrative change of an account, under the
//! administrator's lock, with the product's say ([`AccountHooks::may_administer_in`]), the
//! session version, the reset links, the notices and the audit: [`AccountFlows::administer_in`].

use std::future::Future;

use super::error::FlowError;
use super::execute::{Executed, Reached};
use super::hooks::{AccountHooks, AdminRequest};
use super::{AccountFlows, Inner, SecondFactors};
#[cfg(any(doc, feature = "legacy-recovery-codes"))]
use crate::accounts::lifecycle::OtherWaysIn;
use crate::accounts::lifecycle::{
    self, AccountEvent, AddressCheck, AdminAction, AdminBatch, AdminChange, Decision, Effects,
    Event, Live, NameClaim, Need, Reason, SecondFactorsRemoval, State, Transition,
};
use crate::accounts::{AdminActor, AdminHeld, Held, Renamed};
use crate::stage::{Identity, Mfa};

/// What [`AccountFlows::administer_in`] did, for the whole batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum AdminOutcome {
    /// At least one change was written; [`Administered::done`] lists them, each audited
    /// ([`AccountEvent::Administered`]).
    Done,
    /// Every change finds the account so already (or nothing to remove): nothing was written.
    NothingToDo,
    /// A [`AdminChange::Rename`]'s name is taken. Nothing was written.
    UsernameTaken,
    /// A [`AdminChange::Email`]'s address is another live account's. Nothing was written.
    EmailTaken,
    /// A [`AdminChange::Rename`] of an account awaiting activation inside its window: activate it
    /// first (in the same batch, say). Nothing was written.
    AwaitsActivation,
    /// Refused: the product's `may_administer_in` declined a change, or the account takes no
    /// such change (a temporary password for an account that stays disabled). Each refused
    /// change is audited ([`AccountEvent::AdministrationRefused`]); nothing else was written.
    Refused,
}

impl AdminOutcome {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::NothingToDo => "nothing_to_do",
            Self::UsernameTaken => "username_taken",
            Self::EmailTaken => "email_taken",
            Self::AwaitsActivation => "awaits_activation",
            Self::Refused => "refused",
        }
    }
}

/// A batch of administrative changes made in the product's transaction: the lock, moved to the
/// last stage of the lock order, for the product's own writes in the same transaction (its role
/// or quota columns, written only when [`Self::outcome`] lets them), and what was done.
#[derive(Debug)]
#[must_use = "the accounts stay locked until the transaction ends"]
pub struct Administered<'t> {
    held: AdminHeld<'t, Identity>,
    outcome: AdminOutcome,
    done: Vec<AdminAction>,
    mailed: bool,
}

impl<'t> Administered<'t> {
    /// The lock, at the last stage of the lock order, with the target as written.
    #[must_use = "the lock is for reading the target as written"]
    pub const fn held(&self) -> &AdminHeld<'t, Identity> {
        &self.held
    }

    /// The lock, for the product's writes. Write the product's own columns only when the batch
    /// was not refused ([`Self::outcome`]): a refusal must write nothing.
    pub fn into_held(self) -> AdminHeld<'t, Identity> {
        self.held
    }

    /// What the batch did.
    pub const fn outcome(&self) -> AdminOutcome {
        self.outcome
    }

    /// The changes written, in the order they were applied.
    #[must_use]
    pub fn done(&self) -> &[AdminAction] {
        &self.done
    }

    /// Whether a notice went to the outbox: after the transaction commits, notify the outbox
    /// consumer's wakeup (the one `AccountFlows::new` took), so it goes out at once.
    #[must_use]
    pub const fn mailed(&self) -> bool {
        self.mailed
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Makes `changes` to the account `held` locks (`AccountStore::lock_for_admin`, with the
    /// recency the product asks for: `Recent` for a temporary password, say), all or nothing, in
    /// the product's transaction, which the product commits (design §3.7, 47 2026-12-10):
    ///
    /// 1. A batch that names one kind of change twice, or disables together with a temporary
    ///    password, is refused before anything: [`FlowError::ConflictingChanges`].
    /// 2. The product's [`AccountHooks::may_administer_in`] decides each change, under the locks.
    ///    One `false` refuses the batch: each refused change is audited
    ///    ([`AccountEvent::AdministrationRefused`]), nothing else is written.
    /// 3. Every check before any write, in the canonical order (status, activation, the email
    ///    standing, name, address, password, second factors, sessions), each reading the account
    ///    as the earlier changes leave it: a temporary password for an account that stays
    ///    disabled is refused (audited), a taken name or one of an account awaiting activation
    ///    answers so; nothing is written. A change that finds the account so already is skipped.
    ///    A batch naming a prove or an unprove beside an activation or an address move is
    ///    refused before the product is asked: two decisions of one standing in one batch.
    /// 4. The writes in that order: the target's row, the second factors, the session version
    ///    once, the reset links, the credentials ([`OtherWaysIn::Remove`]), in the lock order.
    /// 5. Each written change's notice and audit ([`AccountEvent::Administered`], with the
    ///    actor), each under its own key.
    ///
    /// A temporary password also ends an access review a password reset made due (47, #689):
    /// the administrator vouches for the account, audited as
    /// [`AccountEvent::AccessReviewFinished`] too, with the actor. The account signs in with the
    /// temporary password, restricted to the password change. Any other change that ends the
    /// sessions leaves the review due and ends the reset's session: the owner resets again.
    ///
    /// Returns the lock at the last stage, for the product's own writes in the same transaction.
    /// After the commit, notify the outbox consumer if [`Administered::mailed`].
    ///
    /// # Errors
    ///
    /// [`FlowError::ConflictingChanges`], a store's or a hook's error; return it from the
    /// transaction so it rolls back.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub fn administer_in<'f, 't: 'f>(
        &'f self,
        held: AdminHeld<'t>,
        changes: &'f [AdminChange<'f>],
        context: &'f H::Context,
    ) -> impl Future<Output = Result<Administered<'t>, FlowError<H::Error>>> + Send + 'f {
        // A plain `fn` around an `async move` block: an `async fn` keeps each argument twice.
        async move {
            let inner = &self.inner;
            let (mut held, actor) = held.into_parts();
            // Decided and the row written in a block that yields the rest's future: the batch, the
            // decisions and the account-stage lock are gone from this future before its await.
            let (outcome, done, rest) = {
                let state = State::Live(Live::of(held.account(), held.locked_at()));
                let mut event = Event::Administer(AdminBatch::new(changes));
                let decided = loop {
                    match lifecycle::next(state, &mut event) {
                        // Nothing can refuse the batch any more: the row is written first, then the
                        // second factors removed, and whether any were there decides the rest.
                        Decision::Need(Need::RemoveSecondFactors(_)) => break None,
                        Decision::Need(need) => inner.learn_in(&held, actor, need).await?,
                        decision @ (Decision::Next(_) | Decision::Refused(_)) => {
                            break Some(outcome_of(state, decision)?);
                        }
                    }
                };
                let removing_asked = decided.is_none();
                let (outcome, planned) = if let Some(decided) = decided {
                    decided
                } else {
                    // The row as a removal that found some leaves it: the row is the same
                    // whatever it finds.
                    let mut removing = event.clone();
                    answer_removal(state, &mut removing, SecondFactorsRemoval::Removed)?;
                    outcome_of(state, lifecycle::next(state, &mut removing))?
                };
                let former = held.account().email().to_owned();
                inner.write_account_in(&mut held, &planned.effects).await?;
                let mut mfa = held.advance();
                let transition = if removing_asked {
                    let removal = remove_second_factors_in(&inner.second_factors, &mut mfa).await?;
                    answer_removal(state, &mut event, removal)?;
                    match outcome_of(state, lifecycle::next(state, &mut event))? {
                        // The row written above must be the one decided now.
                        (AdminOutcome::Done, again)
                            if again.effects.writes == planned.effects.writes =>
                        {
                            again
                        }
                        // Only the removal, and nothing to remove: nothing was written.
                        (AdminOutcome::NothingToDo, _) if planned.effects.writes.is_empty() => {
                            return Ok(Administered {
                                held: AdminHeld::from_parts(mfa.advance(), actor),
                                outcome: AdminOutcome::NothingToDo,
                                done: Vec::new(),
                                mailed: false,
                            });
                        }
                        _ => return Err(FlowError::LifecycleMismatch),
                    }
                } else {
                    planned
                };
                // Removing the other ways in deletes the product's legacy recovery codes too: a
                // user who is left only the password leaves the legacy path for good.
                #[cfg(feature = "legacy-recovery-codes")]
                if outcome == AdminOutcome::Done
                    && changes.iter().any(|change| {
                        matches!(
                            change,
                            AdminChange::TemporaryPassword(_, OtherWaysIn::Remove)
                        )
                    })
                {
                    inner
                        .second_factors
                        .delete_legacy_recovery_codes_in(mfa.auth())
                        .await?;
                }
                let done = if outcome == AdminOutcome::Done {
                    administered(&transition.effects)
                } else {
                    Vec::new()
                };
                let reached = inner
                    .through_links_in(mfa, &transition.effects, transition.state)
                    .await?;
                let Reached::Identity(identity) = reached else {
                    return Err(FlowError::LifecycleMismatch);
                };
                let rest =
                    inner.finish_in(identity, actor.account(), former, transition, Some(context));
                (outcome, done, rest)
            };
            let Executed::Kept { held, mailed } = rest.await? else {
                return Err(FlowError::LifecycleMismatch);
            };
            Ok(Administered {
                held: AdminHeld::from_parts(held, actor),
                outcome,
                done,
                mailed,
            })
        }
    }
}

/// A batch's decision as its outcome and the transition to write: a refusal's is its audits,
/// and the account stays in `state`. A reason a batch never gets is a mismatch.
fn outcome_of<'a, E>(
    state: State,
    decision: Decision<'_, 'a>,
) -> Result<(AdminOutcome, Transition<'a>), FlowError<E>> {
    let refusal = match decision {
        Decision::Next(transition) => return Ok((AdminOutcome::Done, transition)),
        Decision::Refused(refusal) => refusal,
        Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
    };
    let outcome = match refusal.reason {
        Reason::ConflictingChanges => return Err(FlowError::ConflictingChanges),
        Reason::ProductRefused | Reason::NotForThisAccount => AdminOutcome::Refused,
        Reason::UsernameTaken => AdminOutcome::UsernameTaken,
        Reason::EmailTaken => AdminOutcome::EmailTaken,
        Reason::AwaitsActivation => AdminOutcome::AwaitsActivation,
        Reason::NothingToDo => AdminOutcome::NothingToDo,
        Reason::AlreadyReleased
        | Reason::LinkNotValid
        | Reason::NotEligible
        | Reason::PasswordSignInOff
        | Reason::Skipped
        | Reason::Kept
        | Reason::NoAccount
        | Reason::AccountExists
        | Reason::MayNotSignIn
        | Reason::NothingToMail
        | Reason::AccessReviewInProgress => {
            return Err(FlowError::LifecycleMismatch);
        }
    };
    let transition = Transition {
        state,
        effects: Effects {
            audits: refusal.audits,
            ..Effects::default()
        },
    };
    Ok((outcome, transition))
}

impl<H: AccountHooks> Inner<H> {
    /// Learns what deciding the batch needs, under the administrator's lock, and answers it.
    async fn learn_in(
        &self,
        held: &Held<'_>,
        actor: AdminActor,
        need: Need<'_, '_>,
    ) -> Result<(), FlowError<H::Error>> {
        match need {
            Need::MayAdminister { change, ask } => ask.answer(
                self.hooks
                    .may_administer_in(
                        held.auth().transaction(),
                        actor,
                        AdminRequest::Change {
                            target: held.account(),
                            change,
                        },
                    )
                    .await
                    .map_err(FlowError::Hook)?,
            ),
            Need::ClaimName { username, ask } => {
                ask.answer(match self.accounts.claim_name_in(held, username).await? {
                    Renamed::Same => NameClaim::Same,
                    Renamed::Taken => NameClaim::Taken,
                    Renamed::Done => NameClaim::Free,
                });
            }
            Need::CheckAddress { address, ask } => {
                ask.answer(if held.account().email() == address.as_str() {
                    AddressCheck::Same
                } else if self.accounts.address_taken_in(held, address).await? {
                    AddressCheck::Taken
                } else {
                    AddressCheck::Free
                });
            }
            Need::RemoveSecondFactors(_)
            | Need::MayCreate(_)
            | Need::MayDelete(_)
            | Need::MayReleaseName(_)
            | Need::RemoveUnactivated(_)
            | Need::Admits(_)
            | Need::AdmitsNewAddress { .. }
            | Need::NewPasswordHash(_) => return Err(FlowError::LifecycleMismatch),
        }
        Ok(())
    }
}

/// Removes the target's second factors, if the product has Forge's: whether any was there.
/// Without them ([`SecondFactors::None`], always so without feature `mfa`) there is nothing to
/// remove.
#[cfg_attr(
    not(feature = "mfa"),
    expect(
        unused_variables,
        reason = "without feature `mfa` only the arm that removes nothing is left"
    )
)]
pub(super) async fn remove_second_factors_in<E>(
    second_factors: &SecondFactors,
    held: &mut Held<'_, Mfa>,
) -> Result<SecondFactorsRemoval, FlowError<E>> {
    match second_factors {
        #[cfg(feature = "mfa")]
        SecondFactors::Mfa(store) => {
            let removed = store.delete_account_in(held.auth()).await?;
            #[cfg(feature = "legacy-recovery-codes")]
            let found = removed.totp_factor
                || removed.recovery_codes > 0
                || removed.legacy_recovery_codes > 0;
            #[cfg(not(feature = "legacy-recovery-codes"))]
            let found = removed.totp_factor || removed.recovery_codes > 0;
            Ok(if found {
                SecondFactorsRemoval::Removed
            } else {
                SecondFactorsRemoval::NoneFound
            })
        }
        SecondFactors::None(_) => Ok(SecondFactorsRemoval::NoneFound),
    }
}

/// Answers the batch's question of the second factors with `removal`: the one `event` asks
/// once nothing can refuse it.
fn answer_removal<E>(
    state: State,
    event: &mut Event<'_>,
    removal: SecondFactorsRemoval,
) -> Result<(), FlowError<E>> {
    let Decision::Need(Need::RemoveSecondFactors(ask)) = lifecycle::next(state, event) else {
        return Err(FlowError::LifecycleMismatch);
    };
    ask.answer(removal);
    Ok(())
}

/// The changes a transition writes, as its audits name them.
fn administered(effects: &Effects<'_>) -> Vec<AdminAction> {
    effects
        .audits
        .iter()
        .filter_map(|audit| {
            // Only the administration's own audits; any other event names no change.
            if let AccountEvent::Administered(action) = audit.event {
                Some(action)
            } else {
                None
            }
        })
        .collect()
}
