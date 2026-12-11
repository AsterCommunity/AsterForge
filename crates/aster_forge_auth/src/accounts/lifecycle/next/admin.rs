//! An administrator's batch of changes.

use super::super::audit::AccountEvent;
use super::super::effect::{AddressStanding, Sessions, Transition, Write};
use super::super::effect::{Audit, Decision, Effects, FactorRemoval, Hook, Links, Notice};
use super::super::effect::{Reason, Refusal};
use super::super::event::{AddressCheck, AdminBatch, AdminChange, NameClaim, Need, OtherWaysIn};
use super::super::event::{Ask, ChangeFacts, PasswordChangeDue, Permission, SecondFactorsRemoval};
use super::super::state::{AccessReview, EmailChange, Live, Password, Standing, State};
use super::refused;
use crate::accounts::AccountStatus;

/// The order a batch is applied in, whatever order the product gave: the status and the
/// activation first (the checks of the later changes read the account as they leave it), then
/// the name, the address, the password, the second factors and the sessions.
pub(super) const fn rank(change: &AdminChange<'_>) -> u8 {
    match change {
        AdminChange::Status(_) => 0,
        AdminChange::Activate => 1,
        AdminChange::Rename(_) => 2,
        AdminChange::Email(_) => 3,
        AdminChange::TemporaryPassword(..) => 4,
        AdminChange::PasswordChange(_) => 5,
        AdminChange::RemoveSecondFactor => 6,
        AdminChange::EndSessions => 7,
    }
}

/// A batch that names one kind of change twice, or a temporary password together with
/// disabling (it is refused for a disabled account).
fn conflicting(changes: &[AdminChange<'_>]) -> bool {
    let twice = changes.iter().enumerate().any(|(index, change)| {
        changes
            .iter()
            .take(index)
            .any(|earlier| rank(earlier) == rank(change))
    });
    let disables = changes
        .iter()
        .any(|change| matches!(change, AdminChange::Status(AccountStatus::Disabled)));
    let temporary = changes
        .iter()
        .any(|change| matches!(change, AdminChange::TemporaryPassword(..)));
    twice || (disables && temporary)
}

/// The notice a change mails with its audit.
const fn notice(change: &AdminChange<'_>) -> Option<Notice> {
    match change {
        AdminChange::TemporaryPassword(..) => Some(Notice::PasswordChanged),
        AdminChange::RemoveSecondFactor => Some(Notice::SecondFactorRemoved),
        AdminChange::Email(_) => Some(Notice::EmailChanged),
        _ => None,
    }
}

pub(super) fn administer<'e, 'a>(live: Live, batch: &'e mut AdminBatch<'a>) -> Decision<'e, 'a> {
    let AdminBatch {
        changes,
        facts,
        second_factors,
    } = batch;
    let changes: &'a [AdminChange<'a>] = changes;
    if conflicting(changes) {
        return refused(Reason::ConflictingChanges);
    }
    let mut allowed = match allowed(changes, facts) {
        Ok(allowed) => allowed,
        Err(decision) => return decision,
    };
    allowed.sort_by_key(|(change, _)| rank(change));
    // Every check before any write, each on the account as the earlier changes leave it.
    let mut status = live.status;
    let mut pending = live.registration_pending();
    let mut awaiting = matches!(live.standing, Standing::AwaitingActivation(_));
    let mut change_due = live.password.must_change();
    let mut written = Vec::with_capacity(allowed.len());
    for (change, facts) in allowed {
        match change {
            AdminChange::Status(to) => {
                if status == *to {
                    continue;
                }
                status = *to;
            }
            AdminChange::Activate => {
                if !awaiting {
                    continue;
                }
                awaiting = false;
                pending = false;
            }
            AdminChange::Rename(username) => {
                // A registration's name is held until its window ends; moving the hold would wait
                // on the removal's hold lock while holding the account (the removal locks them
                // the other way round).
                if pending {
                    return refused(Reason::AwaitsActivation);
                }
                match facts.claim {
                    None => {
                        return Decision::Need(Need::ClaimName {
                            username,
                            ask: Ask::new(&mut facts.claim),
                        });
                    }
                    Some(NameClaim::Same) => continue,
                    Some(NameClaim::Taken) => return refused(Reason::UsernameTaken),
                    Some(NameClaim::Free) => {}
                }
            }
            AdminChange::Email(address) => match facts.address {
                None => {
                    return Decision::Need(Need::CheckAddress {
                        address,
                        ask: Ask::new(&mut facts.address),
                    });
                }
                Some(AddressCheck::Same) => continue,
                Some(AddressCheck::Taken) => return refused(Reason::EmailTaken),
                Some(AddressCheck::Free) => {}
            },
            AdminChange::PasswordChange(PasswordChangeDue::Required) => change_due = true,
            AdminChange::PasswordChange(PasswordChangeDue::Waived) => {
                // Waived unconditionally (47, #720), even right after a temporary password.
                if !change_due {
                    continue;
                }
                change_due = false;
            }
            AdminChange::TemporaryPassword(..) => {
                change_due = true;
                if status == AccountStatus::Disabled {
                    return Decision::Refused(Refusal {
                        reason: Reason::NotForThisAccount,
                        audits: vec![Audit::of(AccountEvent::AdministrationRefused(
                            change.action(),
                        ))],
                    });
                }
            }
            AdminChange::RemoveSecondFactor | AdminChange::EndSessions => {}
        }
        written.push(change);
    }
    if written
        .iter()
        .any(|change| matches!(change, AdminChange::RemoveSecondFactor))
    {
        match *second_factors {
            None => return Decision::Need(Need::RemoveSecondFactors(Ask::new(second_factors))),
            Some(SecondFactorsRemoval::NoneFound) => {
                written.retain(|change| !matches!(change, AdminChange::RemoveSecondFactor));
            }
            Some(SecondFactorsRemoval::Removed) => {}
        }
    }
    if written.is_empty() {
        return refused(Reason::NothingToDo);
    }
    Decision::Next(transition(live, &written))
}

/// The product decides each change first; one refusal refuses the batch, each refused change
/// audited. Every change with its facts (an answer's slot is the asked change's), once the
/// product allowed them all; else the decision.
fn allowed<'e, 'a>(
    changes: &'a [AdminChange<'a>],
    facts: &'e mut [ChangeFacts],
) -> Result<Vec<(&'a AdminChange<'a>, &'e mut ChangeFacts)>, Decision<'e, 'a>> {
    let mut declined = Vec::new();
    let mut allowed = Vec::with_capacity(changes.len());
    for (change, facts) in changes.iter().zip(facts.iter_mut()) {
        match facts.allowed {
            None => {
                return Err(Decision::Need(Need::MayAdminister {
                    change,
                    ask: Ask::new(&mut facts.allowed),
                }));
            }
            Some(Permission::Refused) => declined.push(Audit::of(
                AccountEvent::AdministrationRefused(change.action()),
            )),
            Some(Permission::Allowed) => {}
        }
        allowed.push((change, facts));
    }
    if declined.is_empty() {
        Ok(allowed)
    } else {
        Err(Decision::Refused(Refusal {
            reason: Reason::ProductRefused,
            audits: declined,
        }))
    }
}

/// The writes of `written`, in the lock order, then each one's notice and audit.
fn transition<'a>(live: Live, written: &[&AdminChange<'a>]) -> Transition<'a> {
    let mut state = live;
    let mut effects = Effects::default();
    for change in written {
        let write = match **change {
            AdminChange::PasswordChange(due) => {
                let has_password = matches!(state.password, Password::Set | Password::Temporary);
                state.password = match (due, has_password) {
                    (PasswordChangeDue::Required, false) => Password::NoneMustChange,
                    (PasswordChangeDue::Required, true) => Password::Temporary,
                    (PasswordChangeDue::Waived, false) => Password::None,
                    (PasswordChangeDue::Waived, true) => Password::Set,
                };
                Write::PasswordChangeDue { to: state.password }
            }
            AdminChange::TemporaryPassword(hash, _) => {
                state.password = Password::Temporary;
                Write::TemporaryPassword(hash.hash())
            }
            AdminChange::Status(to) => {
                state.status = to;
                Write::Status(to)
            }
            AdminChange::Activate => {
                state.standing = Standing::Assumed;
                Write::Activate
            }
            AdminChange::Rename(username) => Write::Rename(username),
            AdminChange::Email(address) => {
                // An administrator can waive the proof, not supply it; an account awaiting
                // activation keeps that standing (and its window).
                let standing = if matches!(state.standing, Standing::AwaitingActivation(_)) {
                    AddressStanding::KeepAwaiting
                } else {
                    state.standing = Standing::Assumed;
                    AddressStanding::Assumed
                };
                state.email_change = EmailChange::None;
                Write::Email { address, standing }
            }
            AdminChange::EndSessions | AdminChange::RemoveSecondFactor => continue,
        };
        effects.writes.push(write);
    }
    // A temporary password ends a due access review (47, #689): the administrator vouches for the
    // account, which still changes the password at its next sign-in. Any other change that ends
    // the sessions leaves the review due, and the reset's session ends with the rest: the owner
    // resets again.
    let temporary = written
        .iter()
        .any(|change| matches!(change, AdminChange::TemporaryPassword(..)));
    let review_ends = temporary && state.access_review == AccessReview::Due;
    if review_ends {
        state.access_review = AccessReview::Done;
        effects.writes.push(Write::FinishAccessReview);
    }
    // Kept only when the flow removed some: it did, before asking again.
    if written
        .iter()
        .any(|change| matches!(change, AdminChange::RemoveSecondFactor))
    {
        effects.second_factors = FactorRemoval::Removed;
    }
    if written
        .iter()
        .any(|change| !matches!(change, AdminChange::Activate | AdminChange::Rename(_)))
    {
        effects.sessions = Some(Sessions::Every);
    }
    if written.iter().any(|change| {
        matches!(
            change,
            AdminChange::TemporaryPassword(..)
                | AdminChange::Status(AccountStatus::Disabled)
                | AdminChange::Email(_)
        )
    }) {
        effects.links.push(Links::PasswordReset);
    }
    // A new address: the pending change was cleared with it, its link goes too.
    if written
        .iter()
        .any(|change| matches!(change, AdminChange::Email(_)))
    {
        effects.links.push(Links::EmailChange);
    }
    if written.iter().any(|change| {
        matches!(
            change,
            AdminChange::TemporaryPassword(_, OtherWaysIn::Remove)
        )
    }) {
        effects.hooks.push(Hook::RemoveCredentials);
    }
    effects.audits = written
        .iter()
        .map(|change| Audit {
            event: AccountEvent::Administered(change.action()),
            notice: notice(change),
        })
        .collect();
    if review_ends {
        // The administrator's, with the batch's actor; the notice is the password's.
        effects
            .audits
            .push(Audit::of(AccountEvent::AccessReviewFinished));
    }
    Transition {
        state: State::Live(state),
        effects,
    }
}
