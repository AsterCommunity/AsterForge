//! The administrator's batch, as its own rules pin them: the canonical order, the waiver, the
//! proof and its withdrawal, each over the states they act on.

use super::*;

/// A batch is applied in one order whatever order the product gave: the status first, then the
/// activation, the name, the address, the password, the second factors, the sessions
/// (`AdminChange`'s rank), and its audits name them so.
#[tokio::test]
async fn a_batch_is_applied_in_the_canonical_order() {
    let inputs = inputs().await;
    let all = changes(&inputs);
    let mut given = all.clone();
    given.reverse();
    // One of each kind (a password change required, not waived; a prove, not an unprove: the
    // two of a rank conflict, and a prove conflicts with an activation and an address move),
    // for a disabled account awaiting activation, enabled and activated.
    let kinds: Vec<AdminChange<'_>> = given
        .iter()
        .copied()
        .filter(|change| {
            !matches!(
                change,
                AdminChange::Status(AccountStatus::Disabled)
                    | AdminChange::TemporaryPassword(_, OtherWaysIn::Keep)
                    | AdminChange::PasswordChange(PasswordChangeDue::Waived)
                    | AdminChange::Prove
                    | AdminChange::Unprove
            )
        })
        .collect();
    let state = State::Live(Live {
        status: AccountStatus::Disabled,
        standing: Standing::AwaitingActivation(Window::Open),
        password: Password::Set,
        email_change: EmailChange::None,
        access_review: AccessReview::Done,
    });
    let mut event = Event::Administer(AdminBatch::new(&kinds));
    let transition = loop {
        match next(state, &mut event) {
            Decision::Need(Need::MayAdminister { ask, .. }) => ask.answer(Permission::Allowed),
            Decision::Need(Need::ClaimName { ask, .. }) => ask.answer(NameClaim::Free),
            Decision::Need(Need::CheckAddress { ask, .. }) => ask.answer(AddressCheck::Free),
            Decision::Need(Need::RemoveSecondFactors(ask)) => {
                ask.answer(SecondFactorsRemoval::Removed);
            }
            Decision::Next(transition) => break transition,
            decision => panic!("the batch is written, not {decision:?}"),
        }
    };
    let audited: Vec<AdminAction> = transition
        .effects
        .audits
        .iter()
        .filter_map(|audit| match audit.event {
            AccountEvent::Administered(action) => Some(action),
            _ => None,
        })
        .collect();
    assert_eq!(
        audited,
        [
            AdminAction::Enable,
            AdminAction::Activate,
            AdminAction::Rename,
            AdminAction::Email,
            AdminAction::TemporaryPassword,
            AdminAction::RequirePasswordChange,
            AdminAction::RemoveSecondFactor,
            AdminAction::EndSessions,
        ]
    );
    // A proof is written between the status and the name (and never beside an activation or an
    // address move, which decide the standing another way): a disabled unchecked account,
    // enabled, proven and renamed, the batch given rename-first.
    let state = State::Live(Live {
        status: AccountStatus::Disabled,
        standing: Standing::Unchecked,
        password: Password::Set,
        email_change: EmailChange::None,
        access_review: AccessReview::Done,
    });
    let batch = [
        AdminChange::Rename(&inputs.username),
        AdminChange::Prove,
        AdminChange::Status(AccountStatus::Active),
    ];
    let mut event = Event::Administer(AdminBatch::new(&batch));
    let transition = loop {
        match next(state, &mut event) {
            Decision::Need(Need::MayAdminister { ask, .. }) => ask.answer(Permission::Allowed),
            Decision::Need(Need::ClaimName { ask, .. }) => ask.answer(NameClaim::Free),
            Decision::Next(transition) => break transition,
            decision => panic!("the batch is written, not {decision:?}"),
        }
    };
    let audited: Vec<AdminAction> = transition
        .effects
        .audits
        .iter()
        .filter_map(|audit| match audit.event {
            AccountEvent::Administered(action) => Some(action),
            _ => None,
        })
        .collect();
    assert_eq!(
        audited,
        [AdminAction::Enable, AdminAction::Prove, AdminAction::Rename]
    );
}

/// While the access review is due, only the reset's sign-in goes on (47, 2026-12-11): any other
/// is refused with its own reason, so the reset's session stays the account's only one. A sign-in
/// that goes on writes nothing; an account that may not sign in, or none, opens no session.
#[test]
fn only_the_resets_sign_in_goes_on_while_the_review_is_due() {
    for state in states() {
        for origin in [SessionOrigin::PasswordReset, SessionOrigin::SignIn] {
            let mut event = Event::SignIn { origin };
            let decision = next(state, &mut event);
            let expected = match state {
                State::Live(live) if !live.may_sign_in() => Some(Reason::MayNotSignIn),
                State::Live(live)
                    if live.access_review == AccessReview::Due
                        && origin == SessionOrigin::SignIn =>
                {
                    Some(Reason::AccessReviewInProgress)
                }
                State::Live(_) => None,
                State::Absent | State::Deleted(_) => Some(Reason::NoAccount),
            };
            match (decision, expected) {
                (Decision::Next(transition), None) => {
                    assert_eq!(transition.state, state, "{state:?} / {origin:?}");
                    assert_eq!(
                        transition.effects,
                        Effects::default(),
                        "{state:?} / {origin:?}"
                    );
                }
                (Decision::Refused(refusal), Some(reason)) => {
                    assert_eq!(refusal.reason, reason, "{state:?} / {origin:?}");
                    assert!(refusal.audits.is_empty(), "{state:?} / {origin:?}");
                }
                (decision, expected) => {
                    panic!("{state:?} / {origin:?}: {decision:?}, expected {expected:?}")
                }
            }
        }
    }
}

/// The administrator's waiver of a password change (47, #720), unconditional: from every live
/// state, a due change is cleared (the password stays, set or not), the sessions end, the
/// waiver is audited and the next sessions are not restricted to the change (a due access review
/// still restricts them to it); with none due, nothing to do. After a temporary password in the
/// same batch, the temporary password stays, no change is due and a due review ends (the
/// temporary password ends it): it signs in unrestricted.
#[tokio::test]
async fn a_waiver_clears_a_due_change_and_keeps_the_password() {
    let inputs = inputs().await;
    let waived = AdminChange::PasswordChange(PasswordChangeDue::Waived);
    let temporary = AdminChange::TemporaryPassword(&inputs.hash, OtherWaysIn::Keep);
    for state in states() {
        let State::Live(before) = state else {
            continue;
        };
        for batch in [vec![waived], vec![waived, temporary]] {
            let context = || format!("{state:?} / {batch:?}");
            let mut event = Event::Administer(AdminBatch::new(&batch));
            let decision = loop {
                let decision = next(state, &mut event);
                if let Decision::Need(Need::MayAdminister { ask, .. }) = decision {
                    ask.answer(Permission::Allowed);
                } else {
                    break decision;
                }
            };
            let with_temporary = batch.len() == 2;
            if with_temporary && before.status == AccountStatus::Disabled {
                assert!(matches!(decision, Decision::Refused(_)), "{}", context());
                continue;
            }
            if !with_temporary && !before.password.must_change() {
                let Decision::Refused(refusal) = decision else {
                    panic!("nothing to waive: {}", context());
                };
                assert_eq!(refusal.reason, Reason::NothingToDo, "{}", context());
                assert!(refusal.audits.is_empty(), "{}", context());
                continue;
            }
            let Decision::Next(transition) = decision else {
                panic!("waived: {}", context());
            };
            let State::Live(after) = transition.state else {
                panic!("stays live: {}", context());
            };
            let expected = if with_temporary || before.password.is_set() {
                Password::Set
            } else {
                Password::None
            };
            assert_eq!(after.password, expected, "{}", context());
            assert!(
                transition
                    .effects
                    .writes
                    .contains(&Write::PasswordDue { to: expected }),
                "{}",
                context()
            );
            assert_eq!(
                transition.effects.sessions,
                Some(Sessions::Every),
                "{}",
                context()
            );
            assert!(
                transition
                    .effects
                    .audits
                    .contains(&Audit::of(AccountEvent::Administered(
                        AdminAction::WaivePasswordChange
                    ))),
                "{}",
                context()
            );
            assert_ne!(
                after.restriction(),
                Restriction::MustChangePassword,
                "{}",
                context()
            );
        }
    }
}

/// An administrator's proof and its withdrawal (47, #891), over every live state. A prove acts
/// on any standing but a proven one: the address proven now, an account awaiting activation out
/// of its wait and window, and nothing else moves (no session, no link, no notice). An unprove
/// acts on the one proven standing: unchecked, and access built on the proof goes — every
/// session and the outstanding reset links end. Either finds the account so already: nothing to
/// do.
#[tokio::test]
async fn an_admin_prove_and_unprove_decide_the_standing() {
    for state in states() {
        let State::Live(before) = state else {
            continue;
        };
        for change in [AdminChange::Prove, AdminChange::Unprove] {
            let context = || format!("{state:?} / {change:?}");
            let single = [change];
            let mut event = Event::Administer(AdminBatch::new(&single));
            let decision = loop {
                let decision = next(state, &mut event);
                if let Decision::Need(Need::MayAdminister { ask, .. }) = decision {
                    ask.answer(Permission::Allowed);
                } else {
                    break decision;
                }
            };
            let proven = before.standing == Standing::Proven;
            let takes = match change {
                AdminChange::Prove => !proven,
                AdminChange::Unprove => proven,
                _ => unreachable!("only a prove and an unprove here"),
            };
            if !takes {
                let Decision::Refused(refusal) = decision else {
                    panic!("nothing to do: {}", context());
                };
                assert_eq!(refusal.reason, Reason::NothingToDo, "{}", context());
                assert!(refusal.audits.is_empty(), "{}", context());
                continue;
            }
            let Decision::Next(transition) = decision else {
                panic!("written: {}", context());
            };
            let State::Live(after) = transition.state else {
                panic!("stays live: {}", context());
            };
            let standing = match change {
                AdminChange::Prove => Standing::Proven,
                AdminChange::Unprove => Standing::Unchecked,
                _ => unreachable!("only a prove and an unprove here"),
            };
            assert_eq!(after, Live { standing, ..before }, "{}", context());
            let mut expected = Effects {
                writes: vec![match change {
                    AdminChange::Prove => Write::Prove,
                    _ => Write::Unprove,
                }],
                audits: vec![Audit::of(AccountEvent::Administered(change.action()))],
                ..Effects::default()
            };
            if matches!(change, AdminChange::Unprove) {
                expected.sessions = Some(Sessions::Every);
                expected.links = vec![
                    Links::Of(Purpose::PasswordReset),
                    Links::Of(Purpose::EmailChange),
                ];
            }
            assert_eq!(transition.effects, expected, "{}", context());
        }
    }
}
