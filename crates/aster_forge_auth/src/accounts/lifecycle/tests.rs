//! The lifecycle over every state and every event: invariants that hold for each pair (not a
//! second copy of the table), and the documentation's table, rendered from [`next`].

mod table;

use std::sync::Arc;

use aster_forge_cache::{CacheMetrics, MemoryCache};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_utils::time::SystemClock;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::{Username, UsernamePolicy};

use super::*;
use crate::accounts::AccountStatus;
use crate::credentials::{
    CredentialVerifier, LoginBackoff, LoginBackoffPolicy, NewPasswordHash, PasswordHashConcurrency,
    PasswordHashRuntime,
};
use crate::tokens::Restriction;

/// Every state.
fn states() -> Vec<State> {
    let mut states = vec![
        State::Absent,
        State::Deleted(DeletedName::Reserved),
        State::Deleted(DeletedName::Released),
    ];
    for status in [AccountStatus::Active, AccountStatus::Disabled] {
        for standing in [
            Standing::AwaitingActivation(Window::Open),
            Standing::AwaitingActivation(Window::Ended),
            Standing::AwaitingActivation(Window::None),
            Standing::Unchecked,
            Standing::Assumed,
            Standing::Proven,
        ] {
            for password in [
                Password::None,
                Password::Set,
                Password::Temporary,
                Password::NoneMustChange,
            ] {
                for pending_email in [false, true] {
                    for review_due in [false, true] {
                        states.push(State::Live(Live {
                            status,
                            standing,
                            password,
                            pending_email,
                            review_due,
                        }));
                    }
                }
            }
        }
    }
    states
}

/// What the events borrow.
struct Inputs {
    hash: NewPasswordHash,
    username: Username,
    address: NormalizedEmail,
}

async fn inputs() -> Inputs {
    let hasher = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    );
    let backoff = LoginBackoff::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::default(),
        Arc::new(SystemClock),
    );
    let verifier = CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
        .await
        .expect("verifier");
    Inputs {
        hash: verifier
            .hash_new_password("a temporary one")
            .await
            .expect("hashed")
            .expect("within the limit"),
        username: UsernamePolicy::ASCII_4_TO_16
            .parse("renamed")
            .expect("a username"),
        address: NormalizedEmail::parse("new@example.test").expect("an address"),
    }
}

/// Every administrative change.
fn changes(inputs: &Inputs) -> Vec<AdminChange<'_>> {
    vec![
        AdminChange::RequirePasswordChange,
        AdminChange::TemporaryPassword(&inputs.hash, OtherWaysIn::Keep),
        AdminChange::TemporaryPassword(&inputs.hash, OtherWaysIn::Remove),
        AdminChange::Status(AccountStatus::Active),
        AdminChange::Status(AccountStatus::Disabled),
        AdminChange::EndSessions,
        AdminChange::Activate,
        AdminChange::RemoveSecondFactor,
        AdminChange::Rename(&inputs.username),
        AdminChange::Email(&inputs.address),
    ]
}

/// Every batch of one or two changes, in both orders.
fn batches<'a>(changes: &'a [AdminChange<'a>]) -> Vec<Vec<AdminChange<'a>>> {
    let mut batches: Vec<Vec<AdminChange<'a>>> =
        changes.iter().map(|change| vec![*change]).collect();
    for first in changes {
        for second in changes {
            batches.push(vec![*first, *second]);
        }
    }
    batches
}

/// Every event without a batch, each fact unknown.
fn events<'a>() -> Vec<Event<'a>> {
    let mut events = vec![
        Event::FinishAccessReview,
        Event::ReleaseName { allowed: None },
    ];
    for name in [NameAfterDeletion::Reserve, NameAfterDeletion::Release] {
        events.push(Event::Delete {
            name,
            allowed: None,
        });
    }
    for named in [false, true] {
        for renamed in [false, true] {
            events.push(Event::RemoveUnactivated {
                named,
                renamed,
                remove: None,
            });
        }
    }
    events
}

/// `event` with `need` answered each way it can be.
fn answered<'a>(event: &Event<'a>, need: Need) -> Vec<Event<'a>> {
    let mut out = Vec::new();
    match (event, need) {
        (Event::Administer(batch), Need::MayAdminister(index)) => {
            for allowed in [false, true] {
                let mut batch = batch.clone();
                batch.set_allowed(index, allowed);
                out.push(Event::Administer(batch));
            }
        }
        (Event::Administer(batch), Need::ClaimName(index)) => {
            for claim in [NameClaim::Same, NameClaim::Taken, NameClaim::Free] {
                let mut batch = batch.clone();
                batch.set_claim(index, claim);
                out.push(Event::Administer(batch));
            }
        }
        (Event::Administer(batch), Need::CheckAddress(index)) => {
            for check in [AddressCheck::Same, AddressCheck::Taken, AddressCheck::Free] {
                let mut batch = batch.clone();
                batch.set_address(index, check);
                out.push(Event::Administer(batch));
            }
        }
        (Event::Administer(batch), Need::RemoveSecondFactors) => {
            for removed in [false, true] {
                let mut batch = batch.clone();
                batch.set_second_factors_removed(removed);
                out.push(Event::Administer(batch));
            }
        }
        (Event::Delete { name, .. }, Need::MayDelete) => {
            for allowed in [false, true] {
                out.push(Event::Delete {
                    name: *name,
                    allowed: Some(allowed),
                });
            }
        }
        (Event::ReleaseName { .. }, Need::MayReleaseName) => {
            for allowed in [false, true] {
                out.push(Event::ReleaseName {
                    allowed: Some(allowed),
                });
            }
        }
        (Event::RemoveUnactivated { named, renamed, .. }, Need::RemoveUnactivated) => {
            for remove in [false, true] {
                out.push(Event::RemoveUnactivated {
                    named: *named,
                    renamed: *renamed,
                    remove: Some(remove),
                });
            }
        }
        (event, need) => panic!("{event:?} asked for {need:?}, which it never learns"),
    }
    out
}

/// Every decision `event` can reach from `state`, each need answered every way, with the events
/// that reached them: (the fully answered event, its decision).
fn decided(state: State, event: Event<'_>) -> Vec<(Event<'_>, Decision<'_>)> {
    let mut done = Vec::new();
    let mut open = vec![(event, 0_usize)];
    while let Some((event, depth)) = open.pop() {
        assert!(depth < 64, "{state:?}: {event:?} never decides");
        match next(state, &event) {
            Decision::Need(need) => {
                open.extend(answered(&event, need).into_iter().map(|e| (e, depth + 1)));
            }
            decision => done.push((event, decision)),
        }
    }
    done
}

/// Every reachable (state, fully answered event, decision).
fn every<'a>(changes: &'a [AdminChange<'a>]) -> Vec<(State, Event<'a>, Decision<'a>)> {
    let batches = batches(changes);
    let mut all = Vec::new();
    for state in states() {
        let mut events = events();
        events.extend(batches.iter().map(|batch| {
            // Leaked for the test's lifetime: the batch borrows its changes.
            let batch: &'a [AdminChange<'a>] = Box::leak(batch.clone().into_boxed_slice());
            Event::Administer(AdminBatch::new(batch))
        }));
        for event in events {
            for (event, decision) in decided(state, event) {
                all.push((state, event, decision));
            }
        }
    }
    all
}

fn batch_of<'e, 'a>(event: &'e Event<'a>) -> &'e [AdminChange<'a>] {
    match event {
        Event::Administer(batch) => batch.changes(),
        _ => &[],
    }
}

fn restriction_rank(restriction: Restriction) -> u8 {
    match restriction {
        Restriction::None => 0,
        Restriction::ReviewAccess => 1,
        Restriction::MustChangePassword => 2,
    }
}

#[tokio::test]
async fn invariants_hold_for_every_state_and_event() {
    let inputs = inputs().await;
    let changes = changes(&inputs);
    let all = every(&changes);
    assert!(all.len() > 10_000, "the space is explored: {}", all.len());
    for (state, event, decision) in &all {
        let context = || format!("{state:?} / {event:?}");
        // Pure: the same answer every time.
        assert_eq!(
            format!("{decision:?}"),
            format!("{:?}", next(*state, event)),
            "{}",
            context()
        );
        match decision {
            Decision::Refused(refusal) => {
                // A refusal writes nothing but audits, and audits only the product's or the
                // account's refusal of an administrator's change.
                let audited = matches!(
                    refusal.reason,
                    Reason::ProductRefused | Reason::NotForThisAccount
                );
                assert_eq!(!refusal.audits.is_empty(), audited, "{}", context());
                for audit in &refusal.audits {
                    assert!(
                        matches!(audit.event, AccountEvent::AdministrationRefused(_)),
                        "{}",
                        context()
                    );
                    assert_eq!(audit.notice, None, "{}", context());
                }
            }
            Decision::Next(transition) => {
                transition_invariants(*state, event, transition, &context);
            }
            Decision::Need(_) => panic!("answered: {}", context()),
        }
    }
}

fn transition_invariants(
    state: State,
    event: &Event<'_>,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    let effects = &transition.effects;
    // No event makes a deleted account live, and only a deletion makes a live one deleted.
    if let State::Deleted(_) = state {
        assert!(!matches!(transition.state, State::Live(_)), "{}", context());
    }
    if matches!(transition.state, State::Deleted(_)) && matches!(state, State::Live(_)) {
        assert!(matches!(event, Event::Delete { .. }), "{}", context());
        assert!(
            matches!(effects.end, End::MarkDeleted { .. }),
            "{}",
            context()
        );
    }
    // The end matches the state after it.
    match effects.end {
        End::MarkDeleted { release_name } => assert_eq!(
            transition.state,
            State::Deleted(if release_name {
                DeletedName::Released
            } else {
                DeletedName::Reserved
            }),
            "{}",
            context()
        ),
        End::Remove => assert_eq!(transition.state, State::Absent, "{}", context()),
        End::ReleaseName => assert_eq!(
            transition.state,
            State::Deleted(DeletedName::Released),
            "{}",
            context()
        ),
        End::Keep | End::ReleaseHold => {}
    }
    let (State::Live(before), State::Live(after)) = (state, transition.state) else {
        return;
    };
    let changes = batch_of(event);
    let wrote = |pick: fn(&Write<'_>) -> bool| effects.writes.iter().any(pick);
    // Every new password ends the reset links.
    if wrote(|write| matches!(write, Write::TemporaryPassword(_))) {
        assert!(
            effects.links.contains(&Links::PasswordReset),
            "{}",
            context()
        );
    }
    // A stricter restriction, a disabled account or a new password: every session ends.
    let stricter = restriction_rank(after.restriction()) > restriction_rank(before.restriction());
    let disabled =
        before.status == AccountStatus::Active && after.status == AccountStatus::Disabled;
    if stricter || disabled || wrote(|write| matches!(write, Write::TemporaryPassword(_))) {
        assert_eq!(effects.sessions, Some(Sessions::Every), "{}", context());
    }
    // Leaving the wait for activation is an activation.
    if matches!(before.standing, Standing::AwaitingActivation(_))
        && !matches!(after.standing, Standing::AwaitingActivation(_))
    {
        assert!(
            changes
                .iter()
                .any(|change| matches!(change, AdminChange::Activate)),
            "{}",
            context()
        );
    }
    // Nothing here proves an address.
    if after.standing == Standing::Proven {
        assert_eq!(before.standing, Standing::Proven, "{}", context());
    }
    // An account that may not sign in becomes one that may only through an administrator's
    // change of its status or activation.
    if !before.may_sign_in() && after.may_sign_in() {
        assert!(
            changes.iter().any(|change| matches!(
                change,
                AdminChange::Activate | AdminChange::Status(AccountStatus::Active)
            )),
            "{}",
            context()
        );
    }
    // Each administrative change written is audited once, with its notice.
    if let Event::Administer(_) = event {
        let audited = effects
            .audits
            .iter()
            .filter(|audit| matches!(audit.event, AccountEvent::Administered(_)))
            .count();
        assert!(audited >= 1 && audited <= changes.len(), "{}", context());
        for audit in &effects.audits {
            let notice = match audit.event {
                AccountEvent::Administered(AdminAction::TemporaryPassword) => {
                    Some(Notice::PasswordChanged)
                }
                AccountEvent::Administered(AdminAction::RemoveSecondFactor) => {
                    Some(Notice::SecondFactorRemoved)
                }
                AccountEvent::Administered(AdminAction::Email) => Some(Notice::EmailChanged),
                _ => None,
            };
            assert_eq!(audit.notice, notice, "{}", context());
        }
    }
}

#[test]
fn the_table_in_the_docs_is_the_code_s() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let inputs = runtime.block_on(inputs());
    table::check(&changes(&inputs));
}

/// A batch is applied in one order whatever order the product gave: the status first, then the
/// activation, the name, the address, the password, the second factors, the sessions
/// (`AdminChange`'s rank), and its audits name them so.
#[tokio::test]
async fn a_batch_is_applied_in_the_canonical_order() {
    let inputs = inputs().await;
    let all = changes(&inputs);
    let mut given = all.clone();
    given.reverse();
    // One of each kind: a disabled account awaiting activation, enabled and activated.
    let kinds: Vec<AdminChange<'_>> = given
        .iter()
        .copied()
        .filter(|change| {
            !matches!(
                change,
                AdminChange::Status(AccountStatus::Disabled)
                    | AdminChange::TemporaryPassword(_, OtherWaysIn::Keep)
            )
        })
        .collect();
    let mut batch = AdminBatch::new(&kinds);
    for (index, change) in kinds.iter().enumerate() {
        batch.set_allowed(index, true);
        match change {
            AdminChange::Rename(_) => batch.set_claim(index, NameClaim::Free),
            AdminChange::Email(_) => batch.set_address(index, AddressCheck::Free),
            _ => {}
        }
    }
    batch.set_second_factors_removed(true);
    let state = State::Live(Live {
        status: AccountStatus::Disabled,
        standing: Standing::AwaitingActivation(Window::Open),
        password: Password::Set,
        pending_email: false,
        review_due: false,
    });
    let Decision::Next(transition) = next(state, &Event::Administer(batch)) else {
        panic!("the batch is written");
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
}
