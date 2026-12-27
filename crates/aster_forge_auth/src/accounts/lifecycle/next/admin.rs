//! An administrator's batch of changes.

use super::super::audit::AccountEvent;
#[cfg(feature = "legacy-recovery-codes")]
use super::super::effect::LegacyRecoveryCodesRemoval;
use super::super::effect::{AddressStanding, Sessions, Transition, Write};
use super::super::effect::{Audit, Decision, Effects, FactorRemoval, Hook, Links, Notice};
use super::super::effect::{Purpose, Reason, Refusal};
use super::super::event::{AddressCheck, AdminBatch, AdminChange, NameClaim, Need, OtherWaysIn};
use super::super::event::{Ask, ChangeFacts, PasswordChangeDue, Permission, SecondFactorsRemoval};
use super::super::state::{AccessReview, EmailChange, Live, Password, Standing, State};
use super::refused;
use crate::accounts::AccountStatus;

/// The order a batch is applied in, whatever order the product gave: the status, the activation
/// and the standing first (the checks of the later changes read the account as they leave it),
/// then the name, the address, the password, the second factors and the sessions. A prove and an
/// unprove share one rank: two of them in a batch conflict, as two statuses do.
pub(super) const fn rank(change: &AdminChange<'_>) -> u8 {
    match change {
        AdminChange::Status(_) => 0,
        AdminChange::Activate => 1,
        AdminChange::Prove | AdminChange::Unprove => 2,
        AdminChange::Rename(_) => 3,
        AdminChange::Email(_) => 4,
        AdminChange::TemporaryPassword(..) => 5,
        AdminChange::PasswordChange(_) => 6,
        AdminChange::RemoveSecondFactor => 7,
        AdminChange::EndSessions => 8,
    }
}

/// A batch that names one kind of change twice, or a temporary password together with
/// disabling (it is refused for a disabled account), or a prove or an unprove beside a change
/// that decides the standing another way (an activation, an address move): two answers to what
/// the account's standing is, in one batch. Run them one call apart.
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
    let standing = changes
        .iter()
        .any(|change| matches!(change, AdminChange::Prove | AdminChange::Unprove));
    let decided_elsewhere = changes
        .iter()
        .any(|change| matches!(change, AdminChange::Activate | AdminChange::Email(_)));
    twice || (disables && temporary) || (standing && decided_elsewhere)
}

/// The notice a change mails with its audit.
const fn notice(change: &AdminChange<'_>) -> Option<Notice> {
    match change {
        AdminChange::TemporaryPassword(..) => Some(Notice::PasswordChanged),
        AdminChange::RemoveSecondFactor => Some(Notice::SecondFactorRemoved),
        AdminChange::Email(_) => Some(Notice::EmailChanged),
        AdminChange::PasswordChange(_)
        | AdminChange::Status(_)
        | AdminChange::EndSessions
        | AdminChange::Activate
        | AdminChange::Prove
        | AdminChange::Unprove
        | AdminChange::Rename(_) => None,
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
    let mut proven = live.standing == Standing::Proven;
    let mut change_due = live.password.must_change();
    let mut written = Vec::with_capacity(allowed.len());
    for (change, facts) in allowed {
        match change {
            AdminChange::Status(to) if status == *to => continue,
            AdminChange::Status(to) => status = *to,
            AdminChange::Activate if !awaiting => continue,
            AdminChange::Activate => {
                awaiting = false;
                pending = false;
            }
            AdminChange::Prove if proven => continue,
            AdminChange::Prove => {
                proven = true;
                awaiting = false;
                pending = false;
            }
            AdminChange::Unprove if !proven => continue,
            AdminChange::Unprove => proven = false,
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
    if asked_second_factors(&mut written, second_factors) {
        return Decision::Need(Need::RemoveSecondFactors(Ask::new(second_factors)));
    }
    if written.is_empty() {
        return refused(Reason::NothingToDo);
    }
    Decision::Next(transition(live, &written))
}

/// Whether the batch's second-factor removal is asked now (the row is written, the factors
/// gone): it is, when the batch asks for a removal; then the answer decides the rest. A removal
/// that found nothing is dropped from `written`.
fn asked_second_factors(
    written: &mut Vec<&AdminChange<'_>>,
    second_factors: &mut Option<SecondFactorsRemoval>,
) -> bool {
    if !written
        .iter()
        .any(|change| matches!(change, AdminChange::RemoveSecondFactor))
    {
        return false;
    }
    match *second_factors {
        None => true,
        Some(SecondFactorsRemoval::NoneFound) => {
            written.retain(|change| !matches!(change, AdminChange::RemoveSecondFactor));
            false
        }
        Some(SecondFactorsRemoval::Removed) => false,
    }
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
                // The password stays, set or not; only whether a change is due follows `due`.
                state.password = state.password.with_change(due);
                Write::PasswordDue { to: state.password }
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
            AdminChange::Prove => {
                state.standing = Standing::Proven;
                Write::Prove
            }
            AdminChange::Unprove => {
                state.standing = Standing::Unchecked;
                Write::Unprove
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
    // A temporary password or a required password change ends a due access review (47, #1013):
    // the administrator vouches for the account, which then changes the password at its next
    // sign-in, unless the same batch waives the change (47, #720: intended), when it signs in
    // unrestricted. Any other change that ends the sessions leaves the review due, and the reset's
    // session ends with the rest: the owner resets again.
    let review_ends = state.access_review == AccessReview::Due
        && written.iter().any(|change| {
            matches!(
                change,
                AdminChange::TemporaryPassword(..)
                    | AdminChange::PasswordChange(PasswordChangeDue::Required)
            )
        });
    if review_ends {
        state.access_review = AccessReview::Done;
        effects.writes.push(Write::FinishAccessReview);
    }
    ends(&mut effects, written);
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

/// What the written changes end together, after each one's own write: the second factors the
/// flow removed, every session but a proof's and an activation's, the reset links a withdrawal,
/// a disabling, a new address or a new password ends, the email-change link a new address or a
/// withdrawal ends, and the product's credentials a temporary password with
/// [`OtherWaysIn::Remove`] ends.
fn ends<'a>(effects: &mut Effects<'a>, written: &[&AdminChange<'a>]) {
    // Kept only when the flow removed some: it did, before asking again.
    if written
        .iter()
        .any(|change| matches!(change, AdminChange::RemoveSecondFactor))
    {
        effects.second_factors = FactorRemoval::Removed;
    }
    if written.iter().any(|change| {
        !matches!(
            change,
            AdminChange::Activate | AdminChange::Rename(_) | AdminChange::Prove
        )
    }) {
        effects.sessions = Some(Sessions::Every);
    }
    if written.iter().any(|change| {
        matches!(
            change,
            AdminChange::TemporaryPassword(..)
                | AdminChange::Status(AccountStatus::Disabled)
                | AdminChange::Email(_)
                | AdminChange::Unprove
        )
    }) {
        effects.links.push(Links::Of(Purpose::PasswordReset));
    }
    // A new address: the pending change was cleared with it, its link goes too. A withdrawal
    // ends the email-change link as well: its confirmation proves the address, so a link mailed
    // before the withdrawal would prove it again at a confirmation made after it. The pending
    // change itself stays: the owner can cancel it, or mail a fresh link and have it judged
    // under the standing the account has now.
    if written
        .iter()
        .any(|change| matches!(change, AdminChange::Email(_) | AdminChange::Unprove))
    {
        effects.links.push(Links::Of(Purpose::EmailChange));
    }
    if written.iter().any(|change| {
        matches!(
            change,
            AdminChange::TemporaryPassword(_, OtherWaysIn::Remove)
        )
    }) {
        effects.hooks.push(Hook::RemoveCredentials);
    }
    // Removing the other ways in deletes the product's legacy recovery codes too: a user who is
    // left only the password leaves the legacy path for good.
    #[cfg(feature = "legacy-recovery-codes")]
    if written.iter().any(|change| {
        matches!(
            change,
            AdminChange::TemporaryPassword(_, OtherWaysIn::Remove)
        )
    }) {
        effects.legacy_recovery_codes = LegacyRecoveryCodesRemoval::Delete;
    }
}
