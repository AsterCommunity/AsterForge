//! The per-event and per-effect rules of the lifecycle invariants, split from
//! `invariants.rs` to keep each file under the 1000-line limit.

use super::super::*;

/// Every new password, the owner's or an administrator's, ends the reset links, and the owner
/// hears of it once.
pub(super) fn password_invariants(effects: &Effects<'_>, context: &dyn Fn() -> String) {
    if effects
        .writes
        .iter()
        .any(|write| matches!(write, Write::TemporaryPassword(_) | Write::Password(_)))
    {
        assert!(
            effects.links.contains(&Links::Of(Purpose::PasswordReset)),
            "{}",
            context()
        );
        assert_eq!(
            effects
                .audits
                .iter()
                .filter(|audit| audit.notice == Some(Notice::PasswordChanged))
                .count(),
            1,
            "{}",
            context()
        );
    }
}

/// How an access review ends (47, #689, #1013): the reset's session finishing it, or an
/// administrator's temporary password or required password change (who vouches for the
/// account); nothing makes one due here (a password reset does). Every other change that ends
/// the sessions leaves it due, so the reset's session ends and the owner resets again.
pub(super) fn review_invariants(
    before: Live,
    after: Live,
    event: &Event<'_>,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    let finished = effects.writes.contains(&Write::FinishAccessReview);
    let by_owner = matches!(
        event,
        Event::FinishAccessReview {
            session: SessionOrigin::PasswordReset
        }
    );
    let temporary_password = batch_of(event)
        .iter()
        .any(|change| matches!(change, AdminChange::TemporaryPassword(..)));
    let required_change = batch_of(event).iter().any(|change| {
        matches!(
            change,
            AdminChange::PasswordChange(PasswordChangeDue::Required)
        )
    });
    let by_administrator = (temporary_password
        && effects
            .writes
            .iter()
            .any(|write| matches!(write, Write::TemporaryPassword(_))))
        || (required_change
            && effects
                .writes
                .iter()
                .any(|write| matches!(write, Write::PasswordDue { .. })));
    assert_eq!(
        finished,
        before.access_review == AccessReview::Due && (by_owner || by_administrator),
        "{}",
        context()
    );
    assert_eq!(
        after.access_review,
        if finished {
            AccessReview::Done
        } else {
            before.access_review
        },
        "{}",
        context()
    );
    // The administrator's end of a review leaves the account to the password change: every
    // session ends, and the next one is restricted to the password change, unless the same
    // administrator waived the change too (47, #720: unconditional), which leaves it unrestricted
    // after a temporary password. A required change keeps the account's password (setting a
    // change due, or none where it had none), so the next session is restricted to the change.
    if finished && !by_owner {
        let waived = batch_of(event).iter().any(|change| {
            matches!(
                change,
                AdminChange::PasswordChange(PasswordChangeDue::Waived)
            )
        });
        let (password, restriction) = if temporary_password && waived {
            (Password::Set, Restriction::None)
        } else if temporary_password {
            (Password::Temporary, Restriction::MustChangePassword)
        } else {
            let password = before.password.with_change(PasswordChangeDue::Required);
            (password, Restriction::MustChangePassword)
        };
        assert_eq!(effects.sessions, Some(Sessions::Every), "{}", context());
        assert_eq!(after.password, password, "{}", context());
        assert_eq!(after.restriction(), restriction, "{}", context());
    }
    // The audit names the end of the review once, whoever ended it.
    let audited = effects
        .audits
        .iter()
        .filter(|audit| audit.event == AccountEvent::AccessReviewFinished)
        .count();
    assert_eq!(audited, usize::from(finished), "{}", context());
}

/// A registration: from no account only, while password sign-in is on, to an active account
/// with its password set, awaiting its activation in a window that runs when the policy asks for
/// one and assumed when not, nothing pending; its one write is the insert with that standing,
/// and nothing is audited (a registration answers alike whether its address is free or taken).
pub(super) fn registration_invariants(
    state: State,
    event: &Event<'_>,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    let Event::Register {
        awaits_activation,
        password_sign_in,
    } = *event
    else {
        unreachable!("not a registration: {}", context());
    };
    assert_eq!(state, State::Absent, "{}", context());
    assert!(password_sign_in, "{}", context());
    let State::Live(after) = transition.state else {
        panic!("a registration makes a live account: {}", context());
    };
    let standing = if awaits_activation {
        Standing::AwaitingActivation(Window::Open)
    } else {
        Standing::Assumed
    };
    assert_eq!(after.standing, standing, "{}", context());
    assert_eq!(
        after,
        Live {
            status: AccountStatus::Active,
            standing: after.standing,
            password: Password::Set,
            email_change: EmailChange::None,
            access_review: AccessReview::Done,
        },
        "{}",
        context()
    );
    assert_eq!(
        transition.effects,
        Effects {
            writes: vec![Write::Create {
                standing: after.standing,
                must_change_password: false,
                status: AccountStatus::Active,
            }],
            ..Effects::default()
        },
        "{}",
        context()
    );
}

/// A creation: from no account only, to an account with the requested status whose address
/// nobody proved, with the password it was given and nothing pending; its one write is the
/// insert with that status, its one audit the creation, and no notice.
pub(super) fn creation_invariants(
    state: State,
    new: &NewAccount<'_>,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    assert_eq!(state, State::Absent, "{}", context());
    let State::Live(after) = transition.state else {
        panic!("a creation makes a live account: {}", context());
    };
    assert_eq!(after.status, new.status, "{}", context());
    assert_eq!(
        after.may_sign_in(),
        new.status == AccountStatus::Active,
        "{}",
        context()
    );
    assert_eq!(after.standing, Standing::Assumed, "{}", context());
    assert_eq!(after.email_change, EmailChange::None, "{}", context());
    assert_eq!(after.access_review, AccessReview::Done, "{}", context());
    assert!(after.password.is_set(), "{}", context());
    assert_eq!(
        after.password.must_change(),
        new.must_change_password,
        "{}",
        context()
    );
    assert_eq!(
        transition.effects,
        Effects {
            writes: vec![Write::Create {
                standing: Standing::Assumed,
                must_change_password: new.must_change_password,
                status: new.status,
            }],
            audits: vec![Audit::of(AccountEvent::Administered(AdminAction::Create))],
            ..Effects::default()
        },
        "{}",
        context()
    );
}

/// An invitation's acceptance makes an account live from none only, active, its address proven,
/// a password set and nothing due: the insert, then the proof, audited once.
#[cfg(feature = "invitations")]
pub(super) fn acceptance_invariants(
    state: State,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    assert_eq!(state, State::Absent, "{}", context());
    let State::Live(after) = transition.state else {
        panic!("an acceptance makes a live account: {}", context());
    };
    assert_eq!(after.status, AccountStatus::Active, "{}", context());
    assert_eq!(after.standing, Standing::Proven, "{}", context());
    assert_eq!(after.password, Password::Set, "{}", context());
    assert_eq!(after.email_change, EmailChange::None, "{}", context());
    assert_eq!(after.access_review, AccessReview::Done, "{}", context());
    assert_eq!(
        transition.effects,
        Effects {
            writes: vec![
                Write::Create {
                    standing: Standing::Assumed,
                    must_change_password: false,
                    status: AccountStatus::Active,
                },
                Write::Prove,
            ],
            audits: vec![Audit::of(AccountEvent::CreatedThroughInvitation)],
            ..Effects::default()
        },
        "{}",
        context()
    );
}

/// What a batch audits and mails.
pub(super) fn batch_invariants(
    event: &Event<'_>,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    if let Event::Administer(_) = event {
        // A batch audits each change it names at most once, each audit an administered change,
        // and beside them the end of the access review its temporary password ended, once.
        let mut seen = Vec::new();
        let mut reviews_finished = 0_usize;
        for audit in &effects.audits {
            let action = match audit.event {
                AccountEvent::Administered(action) => action,
                AccountEvent::AccessReviewFinished => {
                    reviews_finished += 1;
                    assert_eq!(audit.notice, None, "{}", context());
                    continue;
                }
                _ => panic!("a batch audits what it administered: {}", context()),
            };
            assert!(!seen.contains(&action), "{}", context());
            seen.push(action);
        }
        assert!(!seen.is_empty(), "{}", context());
        assert_eq!(
            reviews_finished,
            usize::from(effects.writes.contains(&Write::FinishAccessReview)),
            "{}",
            context()
        );
        // The owner hears of every new password, every new address and every removed second
        // factor, once, and of nothing else.
        let notices = |notice: Notice| {
            effects
                .audits
                .iter()
                .filter(|audit| audit.notice == Some(notice))
                .count()
        };
        let new_passwords = effects
            .writes
            .iter()
            .filter(|write| matches!(write, Write::TemporaryPassword(_)))
            .count();
        let new_addresses = effects
            .writes
            .iter()
            .filter(|write| matches!(write, Write::Email { .. }))
            .count();
        assert_eq!(
            notices(Notice::PasswordChanged),
            new_passwords,
            "{}",
            context()
        );
        assert_eq!(
            notices(Notice::EmailChanged),
            new_addresses,
            "{}",
            context()
        );
        assert_eq!(
            notices(Notice::SecondFactorRemoved),
            usize::from(effects.second_factors != FactorRemoval::Keep),
            "{}",
            context()
        );
    }
}

/// Every write is reflected in the state after it: the writes name it, the store writes exactly
/// them.
pub(super) fn writes_invariants(
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    for write in &effects.writes {
        match *write {
            Write::PasswordDue { to } => {
                assert_eq!(after.password, to, "{}", context());
            }
            Write::TemporaryPassword(_) => {
                // A waiver after it in the batch leaves it set, no change due.
                let waived = effects
                    .writes
                    .contains(&Write::PasswordDue { to: Password::Set });
                let expected = if waived {
                    Password::Set
                } else {
                    Password::Temporary
                };
                assert_eq!(after.password, expected, "{}", context());
            }
            Write::Password(_) => assert_eq!(after.password, Password::Set, "{}", context()),
            // Only a reset writes it, which `reset_invariants` checks whole.
            Write::Reset(_) => panic!("only a reset resets: {}", context()),
            Write::Status(status) => assert_eq!(after.status, status, "{}", context()),
            Write::Activate => assert_eq!(after.standing, Standing::Assumed, "{}", context()),
            Write::Unprove => assert_eq!(after.standing, Standing::Unchecked, "{}", context()),
            Write::Email { standing, .. } => {
                assert_eq!(after.email_change, EmailChange::None, "{}", context());
                match standing {
                    AddressStanding::Assumed => {
                        assert_eq!(after.standing, Standing::Assumed, "{}", context());
                    }
                    AddressStanding::KeepAwaiting => {
                        assert_eq!(after.standing, before.standing, "{}", context());
                    }
                    AddressStanding::Proven => {
                        assert_eq!(after.standing, Standing::Proven, "{}", context());
                    }
                }
            }
            Write::FinishAccessReview => {
                assert_eq!(after.access_review, AccessReview::Done, "{}", context());
            }
            Write::Prove => assert_eq!(after.standing, Standing::Proven, "{}", context()),
            Write::Rename(_) => {}
            // Only the owner's email change writes it, which `email_change_invariants` checks
            // whole.
            Write::PendingEmail(_) => panic!("only an email change pends: {}", context()),
            Write::Create { .. } => panic!("only a creation inserts: {}", context()),
        }
    }
}
