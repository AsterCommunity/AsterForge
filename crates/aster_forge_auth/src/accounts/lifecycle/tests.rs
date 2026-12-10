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
/// Every batch of one, two or three distinct changes, in every order a product may give them
/// (a batch that names one kind twice, `Status` both ways say, is among them: refused).
fn batches<'a>(changes: &'a [AdminChange<'a>]) -> Vec<Vec<AdminChange<'a>>> {
    let mut batches = Vec::new();
    for first in 0..changes.len() {
        batches.push(vec![changes[first]]);
        for second in (0..changes.len()).filter(|&i| i != first) {
            batches.push(vec![changes[first], changes[second]]);
            for third in (0..changes.len()).filter(|&i| i != first && i != second) {
                batches.push(vec![changes[first], changes[second], changes[third]]);
            }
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
            // After one refusal the batch is refused whatever the product says of the rest:
            // explore the later answers only while every earlier one allowed.
            let declined_before = batch.allowed[..index].contains(&Some(false));
            let answers: &[bool] = if declined_before {
                &[true]
            } else {
                &[false, true]
            };
            for &allowed in answers {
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

/// Calls `visit` with every decision `event` can reach from `state`, each need answered every
/// way, and the fully answered event that reached it.
fn decide<'a>(state: State, event: Event<'a>, visit: &mut impl FnMut(&Event<'a>, &Decision<'a>)) {
    let mut open = vec![(event, 0_usize)];
    while let Some((event, depth)) = open.pop() {
        assert!(depth < 64, "{state:?}: {event:?} never decides");
        match next(state, &event) {
            Decision::Need(need) => {
                open.extend(answered(&event, need).into_iter().map(|e| (e, depth + 1)));
            }
            decision => visit(&event, &decision),
        }
    }
}

/// Calls `visit` with every reachable (state, fully answered event, decision); returns how
/// many.
fn every(
    changes: &[AdminChange<'_>],
    mut visit: impl FnMut(State, &Event<'_>, &Decision<'_>),
) -> usize {
    let batches = batches(changes);
    let mut count = 0;
    for state in states() {
        let events = events().into_iter().chain(
            batches
                .iter()
                .map(|batch| Event::Administer(AdminBatch::new(batch))),
        );
        for event in events {
            decide(state, event, &mut |event, decision| {
                count += 1;
                visit(state, event, decision);
            });
        }
    }
    count
}

/// The administrative actions `event` names.
fn actions_of(event: &Event<'_>) -> Vec<AdminAction> {
    match event {
        Event::Administer(batch) => batch.changes().iter().map(AdminChange::action).collect(),
        Event::Delete { .. } => vec![AdminAction::Delete],
        Event::ReleaseName { .. } => vec![AdminAction::ReleaseName],
        Event::RemoveUnactivated { .. } | Event::FinishAccessReview => Vec::new(),
    }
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
    let count = every(&changes, |state, event, decision| {
        let context = || format!("{state:?} / {event:?}");
        match decision {
            Decision::Refused(refusal) => {
                // A refusal mails nothing, and audits only refusals of the batch's own
                // changes, at most one each; nothing it audits was written.
                let actions = actions_of(event);
                let mut seen = Vec::new();
                for audit in &refusal.audits {
                    let AccountEvent::AdministrationRefused(action) = audit.event else {
                        panic!("a refusal audits only refusals: {}", context());
                    };
                    assert!(actions.contains(&action), "{}", context());
                    assert!(!seen.contains(&action), "{}", context());
                    seen.push(action);
                    assert_eq!(audit.notice, None, "{}", context());
                }
            }
            Decision::Next(transition) => {
                transition_invariants(state, event, transition, &context);
            }
            Decision::Need(_) => panic!("answered: {}", context()),
        }
    });
    assert!(count > 500_000, "the space is explored: {count}");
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
    batch_invariants(event, effects, context);
    writes_invariants(before, after, effects, context);
}

/// What a batch audits and mails.
fn batch_invariants(event: &Event<'_>, effects: &Effects<'_>, context: &dyn Fn() -> String) {
    if let Event::Administer(_) = event {
        // A batch audits each change it names at most once, each audit an administered change.
        let mut seen = Vec::new();
        for audit in &effects.audits {
            let AccountEvent::Administered(action) = audit.event else {
                panic!("a batch audits what it administered: {}", context());
            };
            assert!(!seen.contains(&action), "{}", context());
            seen.push(action);
        }
        assert!(!seen.is_empty(), "{}", context());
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
            usize::from(effects.second_factors),
            "{}",
            context()
        );
    }
}

/// Every write is reflected in the state after it: the writes name it, the store writes exactly
/// them.
fn writes_invariants(
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    for write in &effects.writes {
        match *write {
            Write::RequirePasswordChange { to } => {
                assert_eq!(after.password, to, "{}", context());
            }
            Write::TemporaryPassword(_) => {
                assert_eq!(after.password, Password::Temporary, "{}", context());
            }
            Write::Status(status) => assert_eq!(after.status, status, "{}", context()),
            Write::Activate => assert_eq!(after.standing, Standing::Assumed, "{}", context()),
            Write::Email { standing, .. } => {
                assert!(!after.pending_email, "{}", context());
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
            Write::FinishAccessReview => assert!(!after.review_due, "{}", context()),
            Write::Rename(_) => {}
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
