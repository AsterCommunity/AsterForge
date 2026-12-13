//! Email codes as a second factor (K6b, design §3.4): offered for an assumed or proven address
//! when the product says so, mailed within the account's and the address's allowance, checked in
//! the second-factor step with the shared budget and the code's own attempts.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::{AccountStoreError, CorruptValue};
use aster_forge_auth::flows::{EmailCodeSend, FlowError};
use aster_forge_auth::mfa::SecondFactorBudget;
use aster_forge_auth::sessions::{PendingToken, Sessions};
use aster_forge_auth::sign_in::{
    ContinuedLock, FirstFactor, PasskeyVerification, ReverifyLock, SecondFactorInput,
    SignInDecision, SignInLock,
};
use aster_forge_auth::stage::Flow;

use super::admin::{budget, find_account, mfa, notices, sessions};
use super::email_change::signed_in;
use super::*;

/// Every email-code case, boxed where it is built (as a `contract.rs` group).
pub(super) fn cases(backend: Backend) -> std::pin::Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        Box::pin(a_code_signs_in_and_proves_an_assumed_address(backend)).await;
        Box::pin(codes_go_only_to_vouched_addresses(backend)).await;
        Box::pin(a_stored_address_that_does_not_parse_is_a_corrupt_row(
            backend,
        ))
        .await;
        Box::pin(a_registration_factor_needs_the_second_factor(backend)).await;
        Box::pin(the_allowances_and_attempts_hold(backend)).await;
        Box::pin(a_code_to_a_former_address_is_refused(backend)).await;
        Box::pin(email_codes_answers_belong_to_their_sign_in(backend)).await;
    })
}

/// Email codes are a second factor of `id`, by the product's word.
fn use_email_codes(world: &World, id: i64) {
    world
        .hooks
        .0
        .email_codes
        .lock()
        .expect("email codes")
        .insert(AccountId::new(id));
}

/// A sign-in of `id` by its first factor alone (a passkey without user verification), at the
/// second-factor step without a code: the decision, and the pending token when a code is needed.
async fn start(
    world: &World,
    flows: &AccountFlows<Hooks>,
    id: i64,
) -> (&'static str, Option<PendingToken>) {
    start_with(world, flows, id, SecondFactorInput::None).await
}

/// [`start`] with `input` at the second-factor step.
async fn start_with(
    world: &World,
    flows: &AccountFlows<Hooks>,
    id: i64,
    input: SecondFactorInput<'_>,
) -> (&'static str, Option<PendingToken>) {
    let factor = FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::PresenceOnly,
    );
    start_from(world, flows, factor, input).await
}

/// [`start_with`] from `factor`.
async fn start_from(
    world: &World,
    flows: &AccountFlows<Hooks>,
    factor: FirstFactor,
    input: SecondFactorInput<'_>,
) -> (&'static str, Option<PendingToken>) {
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts
            .lock_first_factor(auth, &factor)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("the account may sign in");
        };
        let email_codes = flows.email_codes_in(&pending, &"sign-in").await?;
        let decision = store
            .second_factor_in(pending, input, &budget, &email_codes)
            .await
            .map_err(FlowError::Mfa)?;
        Ok::<_, FlowError<HookFailed>>(match decision {
            SignInDecision::SecondFactorNeeded(token) => ("second_factor_needed", Some(token)),
            other => (other.as_str(), None),
        })
    })
    .await
    .expect("start")
}

/// Mails a code for the waiting sign-in `token`; `None` when it no longer continues.
async fn send(
    world: &World,
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    token: &PendingToken,
) -> Option<EmailCodeSend> {
    let found = sessions
        .find_pending(CookieHeaders::new(
            &[pending_header(token).as_str()],
            https(),
        ))
        .await
        .expect("lookup")?;
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let ContinuedLock::Pending(pending) = accounts
            .continue_sign_in(auth, &found)
            .await
            .map_err(FlowError::Accounts)?
        else {
            return Ok(None);
        };
        Ok::<_, FlowError<HookFailed>>(Some(flows.send_email_code_in(pending, &"send").await?))
    })
    .await
    .expect("send")
}

/// Gives `code` to the waiting sign-in `token`: the decision's name, or `gone` when it no longer
/// continues.
async fn verify(
    world: &World,
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    token: &PendingToken,
    code: &str,
    budget: &SecondFactorBudget,
) -> &'static str {
    let Some(found) = sessions
        .find_pending(CookieHeaders::new(
            &[pending_header(token).as_str()],
            https(),
        ))
        .await
        .expect("lookup")
    else {
        return "gone";
    };
    let (store, accounts) = (mfa(world), world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let ContinuedLock::Pending(pending) = accounts
            .continue_sign_in(auth, &found)
            .await
            .map_err(FlowError::Accounts)?
        else {
            return Ok("gone");
        };
        let email_codes = flows.email_codes_in(&pending, &"sign-in").await?;
        let decision = store
            .second_factor_in(
                pending,
                SecondFactorInput::EmailCode(code),
                budget,
                &email_codes,
            )
            .await
            .map_err(FlowError::Mfa)?;
        Ok::<_, FlowError<HookFailed>>(decision.as_str())
    })
    .await
    .expect("verify")
}

/// The code of the last email-code mail to `address`.
async fn last_code(world: &World, address: &str) -> String {
    let rows = world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT payload_json FROM aster_forge_mail_outbox \
                 WHERE template_code = 'email_code' AND to_address = '{address}' ORDER BY id"
            ),
        ))
        .await
        .expect("query");
    let payload: serde_json::Value = serde_json::from_str(
        &rows
            .last()
            .expect("a code mail")
            .try_get_by_index::<String>(0)
            .expect("payload"),
    )
    .expect("JSON");
    payload["code"].as_str().expect("a code").to_owned()
}

/// A code that is not `code`, of its length.
fn wrong(code: &str) -> String {
    code.chars()
        .map(|digit| if digit == '0' { '1' } else { '0' })
        .collect()
}

/// An account without TOTP whose second factors include email codes needs a code: the step asks
/// for one, a code is mailed to its address, a wrong one is rejected (and committed), the right
/// one signs in and proves the assumed address, audited once; the sign-in is then spent, and a
/// later code of the proven address proves (and audits) nothing.
pub(super) async fn a_code_signs_in_and_proves_an_assumed_address(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 61, "assumed", "active").await;
    use_email_codes(&world, 61);
    let sessions = sessions(&world).await;
    let budget = budget(&world).await;
    let (flows, _worker) = world.flows();
    let (decision, token) = start(&world, &flows, 61).await;
    assert_eq!(decision, "second_factor_needed", "no TOTP, but email codes");
    let token = token.expect("a pending sign-in");
    assert!(matches!(
        send(&world, &flows, &sessions, &token).await,
        Some(EmailCodeSend::Sent { .. })
    ));
    let code = last_code(&world, "user61@example.com").await;
    assert_eq!(
        verify(&world, &flows, &sessions, &token, &wrong(&code), &budget).await,
        "rejected"
    );
    assert_eq!(
        verify(&world, &flows, &sessions, &token, &code, &budget).await,
        "completed"
    );
    assert!(find_account(&world, 61).await.standing().is_proven());
    assert_eq!(
        verify(&world, &flows, &sessions, &token, &code, &budget).await,
        "gone",
        "the sign-in completed once"
    );
    world.clock.set(at(T0 + 61));
    let again = start(&world, &flows, 61).await.1.expect("pending");
    assert!(matches!(
        send(&world, &flows, &sessions, &again).await,
        Some(EmailCodeSend::Sent { .. })
    ));
    let code = last_code(&world, "user61@example.com").await;
    assert_eq!(
        verify(&world, &flows, &sessions, &again, &code, &budget).await,
        "completed"
    );
    let audits = world.audits().await;
    assert!(
        audits
            .iter()
            .any(|(event, id, _)| { *event == AccountEvent::EmailCodeSent && id.get() == 61 })
    );
    let proofs: Vec<_> = audits
        .iter()
        .filter(|(event, _, _)| *event == AccountEvent::ProvenByEmailCode)
        .collect();
    assert_eq!(proofs.len(), 1, "the proof is audited once: {proofs:?}");
    assert!(
        proofs
            .iter()
            .all(|(_, id, context)| id.get() == 61 && *context == "sign-in"),
        "{proofs:?}"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// R10: a code never goes to an address nobody vouched for. An unchecked account, or one the
/// product doesn't give email codes, signs in without a code and is mailed none; a confirmation
/// in place is never offered email codes.
pub(super) async fn codes_go_only_to_vouched_addresses(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 62, "unchecked", "active").await;
    seed(&world.db, 63, "proven", "active").await;
    use_email_codes(&world, 62);
    let (flows, _worker) = world.flows();
    assert_eq!(
        start(&world, &flows, 62).await.0,
        "completed",
        "not required"
    );
    assert_eq!(
        start_with(&world, &flows, 62, SecondFactorInput::EmailCode("123456"))
            .await
            .0,
        "rejected",
        "not offered: an email code passes nothing"
    );
    assert_eq!(
        start(&world, &flows, 63).await.0,
        "completed",
        "not the product's"
    );
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 63).await;
    use_email_codes(&world, 63);
    let accounts = world.accounts.clone();
    let offered = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let ReverifyLock::Pending(pending) = accounts
            .reverify(auth, &proof)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("a live session");
        };
        Ok::<_, FlowError<HookFailed>>(flows.email_codes_in(&pending, &"sign-in").await?.offered())
    })
    .await
    .expect("reverify");
    assert!(!offered, "not for a confirmation in place");
    assert_eq!(notices(&world, "email_code").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An account whose stored address does not parse (written by hand, not by the store) is mailed
/// no code: sending refuses with `CorruptRow` naming the column, and the parse error is its
/// source.
pub(super) async fn a_stored_address_that_does_not_parse_is_a_corrupt_row(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 64, "assumed", "active").await;
    use_email_codes(&world, 64);
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let (decision, token) = start(&world, &flows, 64).await;
    assert_eq!(decision, "second_factor_needed");
    let token = token.expect("a pending sign-in");
    world
        .db
        .execute_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!("UPDATE {ACCOUNTS_TABLE} SET email = 'not an address' WHERE id = 64"),
        ))
        .await
        .expect("an address the store never writes");
    let found = sessions
        .find_pending(CookieHeaders::new(
            &[pending_header(&token).as_str()],
            https(),
        ))
        .await
        .expect("lookup")
        .expect("the sign-in waits");
    let accounts = world.accounts.clone();
    let sent = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let ContinuedLock::Pending(pending) = accounts
            .continue_sign_in(auth, &found)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("the sign-in continues");
        };
        flows.send_email_code_in(pending, &"send").await
    })
    .await;
    assert!(
        matches!(
            &sent,
            Err(FlowError::Accounts(AccountStoreError::CorruptRow {
                column: "email",
                problem: CorruptValue::Address(_),
                ..
            }))
        ),
        "{sent:?}"
    );
    assert_eq!(notices(&world, "email_code").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// One code a minute per account and per address (one decision for both: a used-up allowance
/// writes nothing); a newer code replaces the older one and keeps the attempts the sign-in spent,
/// so once they run out only a new sign-in gets a code; the budget is taken before any code is
/// read.
pub(super) async fn the_allowances_and_attempts_hold(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 64, "proven", "active").await;
    use_email_codes(&world, 64);
    let sessions = sessions(&world).await;
    let budget = budget(&world).await;
    let (flows, _worker) = world.flows();
    let token = start(&world, &flows, 64).await.1.expect("pending");
    let slots = cooldown_rows(&world).await;
    assert!(matches!(
        send(&world, &flows, &sessions, &token).await,
        Some(EmailCodeSend::Sent { .. })
    ));
    assert_eq!(
        cooldown_rows(&world).await - slots,
        2,
        "a slot for the account and one for its address"
    );
    let first = last_code(&world, "user64@example.com").await;
    assert!(matches!(
        send(&world, &flows, &sessions, &token).await,
        Some(EmailCodeSend::Limited { .. })
    ));
    assert_eq!(notices(&world, "email_code").await, 1, "nothing mailed");
    world.clock.set(at(T0 + 61));
    assert!(matches!(
        send(&world, &flows, &sessions, &token).await,
        Some(EmailCodeSend::Sent { .. })
    ));
    let superseded = world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_mail_outbox \
             WHERE template_code = 'email_code' AND status = 'superseded'",
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count");
    assert_eq!(superseded, 1, "the older code's unsent mail is superseded");
    // A new code never equals the one it replaces.
    let second = last_code(&world, "user64@example.com").await;
    assert_eq!(
        verify(&world, &flows, &sessions, &token, &first, &budget).await,
        "rejected",
        "replaced by the newer code (one attempt of the newer one spent)"
    );
    for _ in 0..2 {
        assert_eq!(
            verify(&world, &flows, &sessions, &token, &wrong(&second), &budget).await,
            "rejected"
        );
    }
    assert_eq!(
        verify(&world, &flows, &sessions, &token, &second, &budget).await,
        "rejected",
        "three attempts, all spent"
    );
    world.clock.set(at(T0 + 122));
    assert_eq!(
        send(&world, &flows, &sessions, &token).await,
        Some(EmailCodeSend::SignInAgain),
        "a code mailed again keeps the attempts the sign-in spent"
    );
    assert_eq!(notices(&world, "email_code").await, 2, "nothing mailed");
    // A new sign-in, the first factor again, gets a code with the policy's attempts (after the
    // minute the refused request's allowance slot took).
    world.clock.set(at(T0 + 183));
    let one = one_attempt_budget(&world).await;
    let again = start(&world, &flows, 64).await.1.expect("pending");
    assert!(matches!(
        send(&world, &flows, &sessions, &again).await,
        Some(EmailCodeSend::Sent { .. })
    ));
    let third = last_code(&world, "user64@example.com").await;
    assert_eq!(
        verify(&world, &flows, &sessions, &again, &wrong(&third), &one).await,
        "rejected"
    );
    assert_eq!(
        verify(&world, &flows, &sessions, &again, &third, &one).await,
        "limited",
        "the budget before the code"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A code mailed to an address the account no longer has is refused, and proves nothing.
pub(super) async fn a_code_to_a_former_address_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 65, "assumed", "active").await;
    use_email_codes(&world, 65);
    let sessions = sessions(&world).await;
    let budget = budget(&world).await;
    let (flows, _worker) = world.flows();
    let token = start(&world, &flows, 65).await.1.expect("pending");
    assert!(matches!(
        send(&world, &flows, &sessions, &token).await,
        Some(EmailCodeSend::Sent { .. })
    ));
    let code = last_code(&world, "user65@example.com").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email = 'moved65@example.com' WHERE id = 65"
        ))
        .await
        .expect("moved");
    assert_eq!(
        verify(&world, &flows, &sessions, &token, &code, &budget).await,
        "rejected"
    );
    assert_eq!(
        find_account(&world, 65).await.standing(),
        aster_forge_auth::accounts::EmailStanding::Assumed
    );
    assert!(
        !world
            .audits()
            .await
            .iter()
            .any(|(event, _, _)| *event == AccountEvent::ProvenByEmailCode),
        "no proof, no audit"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The allowance rows.
async fn cooldown_rows(world: &World) -> i64 {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_auth_verification_cooldowns",
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count")
}

/// A budget that admits one attempt, then none for a minute.
async fn one_attempt_budget(world: &World) -> SecondFactorBudget {
    use aster_forge_cache::{
        CacheMetrics, GcraFallback, GcraLimitConfig, GcraLimiter, MemoryCache, RedisEvictionPolicy,
    };
    use std::num::{NonZeroU32, NonZeroU64};

    let limiter = GcraLimiter::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        RedisEvictionPolicy::RequireNoEviction,
        world.clock.clone() as Arc<dyn aster_forge_utils::time::TimeSource>,
    )
    .await
    .expect("limiter");
    SecondFactorBudget::new(
        limiter,
        GcraLimitConfig::new(
            NonZeroU64::new(60).expect("seconds"),
            NonZeroU32::new(1).expect("burst"),
        )
        .expect("limit"),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.one-attempt"),
        GcraFallback::Local,
    )
}

/// A code passes only the pending sign-in it was mailed for: a later sign-in of the same account,
/// or a new session, given it is rejected.
/// An `EmailCodes` answer passes only the sign-in it was computed for: another account's, or an
/// earlier sign-in's of the same account, is refused as a product bug, not taken as "none".
pub(super) async fn email_codes_answers_belong_to_their_sign_in(backend: Backend) {
    use aster_forge_auth::mfa::{EmailCodeError, MfaStoreError};

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 66, "proven", "active").await;
    seed(&world.db, 67, "proven", "active").await;
    use_email_codes(&world, 66);
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let token = start(&world, &flows, 66).await.1.expect("pending");
    assert!(matches!(
        send(&world, &flows, &sessions, &token).await,
        Some(EmailCodeSend::Sent { .. })
    ));
    let code = last_code(&world, "user66@example.com").await;
    // A later continued sign-in of the same account, with no code of its own yet.
    let later = start(&world, &flows, 66).await.1.expect("pending");
    let budget = budget(&world).await;
    assert_eq!(
        verify(&world, &flows, &sessions, &later, &code, &budget).await,
        "rejected",
        "mailed for the earlier sign-in"
    );
    let code = {
        world.clock.set(at(T0 + 61));
        assert!(matches!(
            send(&world, &flows, &sessions, &token).await,
            Some(EmailCodeSend::Sent { .. })
        ));
        last_code(&world, "user66@example.com").await
    };
    assert_eq!(
        start_with(&world, &flows, 66, SecondFactorInput::EmailCode(&code))
            .await
            .0,
        "rejected",
        "a new session: no code was mailed for it"
    );
    // Answers computed in earlier transactions: account 67's (not offered), and an earlier
    // sign-in of 66 (offered).
    let theirs = answer(&world, &flows, 67).await;
    assert!(!theirs.offered());
    let earlier = answer(&world, &flows, 66).await;
    assert!(earlier.offered());
    for (kept, whose) in [
        (&theirs, "another account's"),
        (&earlier, "an earlier sign-in's"),
    ] {
        let refused = step_with(&world, 66, kept).await;
        assert!(
            matches!(
                refused,
                Err(FlowError::Mfa(MfaStoreError::EmailCode(
                    EmailCodeError::AnotherSignIn
                )))
            ),
            "{whose} answer: {refused:?}"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The `EmailCodes` answer of a new sign-in of `id`, kept past its transaction.
async fn answer<'f>(
    world: &World,
    flows: &'f AccountFlows<Hooks>,
    id: i64,
) -> aster_forge_auth::sign_in::EmailCodes<'f> {
    let factor = FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::PresenceOnly,
    );
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts
            .lock_first_factor(auth, &factor)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("the account may sign in");
        };
        flows
            .email_codes_in(&pending.advance::<Flow>(), &"sign-in")
            .await
    })
    .await
    .expect("answer")
}

/// A new sign-in of `id` without a code, given `kept` instead of its own answer.
async fn step_with(
    world: &World,
    id: i64,
    kept: &aster_forge_auth::sign_in::EmailCodes<'_>,
) -> Result<&'static str, FlowError<HookFailed>> {
    let factor = FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::PresenceOnly,
    );
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts
            .lock_first_factor(auth, &factor)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("the account may sign in");
        };
        let decision = store
            .second_factor_in(pending, SecondFactorInput::None, &budget, kept)
            .await
            .map_err(FlowError::Mfa)?;
        Ok(decision.as_str())
    })
    .await
}

/// A registration's first factor is one factor, as a password is (#682): with email codes a
/// second factor of the new account, the sign-in it starts waits for the code instead of
/// completing.
pub(super) async fn a_registration_factor_needs_the_second_factor(backend: Backend) {
    use aster_forge_auth::flows::NewStanding;

    use super::registration::{Outcome, register_with};

    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let Outcome::SignIn(factor) = register_with(
        &world,
        &flows,
        "alice",
        "alice@example.com",
        NewStanding::Assumed,
    )
    .await
    .expect("registered") else {
        panic!("an assumed account may sign in at once");
    };
    use_email_codes(&world, factor.account().get());
    let (decision, token) = start_from(&world, &flows, factor, SecondFactorInput::None).await;
    assert_eq!(decision, "second_factor_needed", "one factor, not both");
    assert!(token.is_some(), "a pending sign-in waits for the code");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
