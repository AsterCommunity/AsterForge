//! `SQLite` coverage of the verification store; `PostgreSQL`/`MySQL` run the
//! shared scenarios in `tests/verification_backends.rs`.

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

use super::*;
use crate::connection::{DatabaseConfig, connect};
use crate::interleave::Scenario;
use crate::transaction::with_transaction;

const RESET: VerificationPurpose = VerificationPurpose::new("password_reset");
const CHANGE: VerificationPurpose = VerificationPurpose::new("contact_change");
const LOGIN_CODE: VerificationPurpose = VerificationPurpose::new("login.email_code");

fn test_code_key() -> CodeHashKey {
    CodeHashKey::new(vec![7_u8; 32]).unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
}

fn secs(seconds: i64) -> chrono::Duration {
    chrono::Duration::seconds(seconds)
}

fn micros(value: i64) -> chrono::Duration {
    chrono::Duration::microseconds(value)
}

fn subject(value: &str) -> VerificationSubject {
    VerificationSubject::new(value).unwrap()
}

fn target(value: &str) -> VerificationTarget {
    VerificationTarget::new(value).unwrap()
}

const TTL: Lifetime = Lifetime::from_secs(10 * 60);

fn lifetime(duration: Duration) -> Lifetime {
    Lifetime::new(duration).unwrap()
}

/// Finds a link by its raw secret, as a flow does before locking the owner.
async fn found_secret<C: ConnectionTrait>(
    store: &VerificationStore,
    db: &C,
    purpose: VerificationPurpose,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<Option<FoundLink>, VerificationError> {
    match LinkSecret::parse(secret) {
        Some(secret) => store.find_link(db, purpose, &secret, now).await,
        None => Ok(None),
    }
}

/// The record of the live link for a raw secret.
async fn find_secret<C: ConnectionTrait>(
    store: &VerificationStore,
    db: &C,
    purpose: VerificationPurpose,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<Option<VerificationRecord>, VerificationError> {
    Ok(found_secret(store, db, purpose, secret, now)
        .await?
        .map(|found| found.record().clone()))
}

/// Finds and consumes a link by its raw secret in one go.
async fn consume_secret<C: ConnectionTrait>(
    store: &VerificationStore,
    db: &C,
    purpose: VerificationPurpose,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<Option<VerificationRecord>, VerificationError> {
    match found_secret(store, db, purpose, secret, now).await? {
        Some(found) => store.consume_link(db, found, now).await,
        None => Ok(None),
    }
}

async fn bare_db() -> DatabaseConnection {
    connect(&DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .await
    .unwrap()
}

async fn create_schema(db: &DatabaseConnection) {
    use crate::schema::{verification_cooldowns as cooldowns, verification_tokens as tokens};
    crate::schema::create_test_table(
        db,
        token::Entity,
        &[
            (tokens::TOKEN_HASH_INDEX, &[tokens::TOKEN_HASH], false),
            (tokens::EXPIRES_AT_INDEX, &[tokens::EXPIRES_AT], false),
        ],
    )
    .await;
    crate::schema::create_test_table(
        db,
        cooldown::Entity,
        &[(
            cooldowns::AVAILABLE_AT_INDEX,
            &[cooldowns::AVAILABLE_AT],
            false,
        )],
    )
    .await;
}

async fn db() -> DatabaseConnection {
    let db = bare_db().await;
    create_schema(&db).await;
    db
}

async fn stored_rows(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT purpose || '|' || subject || '|' || kind || '|' || token_hash || '|' || \
         COALESCE(target, '') || '|' || attempts_left FROM aster_forge_verification_tokens",
    ))
    .await
    .unwrap()
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).unwrap())
    .collect()
}

#[test]
fn purposes_accept_only_the_documented_alphabet_and_length() {
    for valid in [
        "a",
        "password_reset",
        "login.email_code",
        "ext:verify-email",
        "0",
        &"a".repeat(64),
    ] {
        assert!(is_valid_purpose(valid.as_bytes()), "{valid}");
    }
    for invalid in [
        "",
        "Password",
        "with space",
        "tab\t",
        "slash/",
        "ü",
        &"a".repeat(65),
    ] {
        assert!(!is_valid_purpose(invalid.as_bytes()), "{invalid:?}");
    }
    assert_eq!(RESET.as_str(), "password_reset");
    assert_eq!(
        format!("{RESET:?}"),
        "VerificationPurpose(\"password_reset\")"
    );
}

#[test]
#[should_panic(expected = "verification purpose")]
fn an_invalid_purpose_built_at_runtime_panics() {
    let name: &'static str = Box::leak(String::from("Not Valid").into_boxed_str());
    let _ = VerificationPurpose::new(name);
}

#[test]
fn subjects_targets_and_policies_validate_their_boundaries() {
    assert!(VerificationSubject::new("").is_err());
    assert!(VerificationSubject::new("x".repeat(191)).is_ok());
    assert!(VerificationSubject::new("x".repeat(192)).is_err());
    assert!(VerificationSubject::new("a\nb").is_err());
    assert!(VerificationSubject::new("a\u{7f}").is_err());
    assert!(VerificationSubject::new("user 42 ü").is_ok());
    assert!(VerificationSubject::new(" 42").is_err());
    assert!(VerificationSubject::new("42 ").is_err());

    assert!(VerificationTarget::new("").is_ok());
    assert!(VerificationTarget::new("x".repeat(512)).is_ok());
    assert!(VerificationTarget::new("x".repeat(513)).is_err());
    assert!(VerificationTarget::new("a\0b").is_err());
    assert!(VerificationTarget::new("ünïcode@example.com").is_ok());

    for (digits, attempts, ok) in [
        (5, 5, false),
        (6, 5, true),
        (10, 5, true),
        (11, 5, false),
        (8, 0, false),
        (8, 1, true),
        (8, 20, true),
        (8, 21, false),
    ] {
        assert_eq!(
            VerificationCodePolicy::new(digits, attempts, TTL).is_ok(),
            ok,
            "{digits} {attempts}"
        );
    }
    for (ttl, ok) in [
        (Duration::ZERO, false),
        (Duration::from_millis(999), false),
        (Duration::from_secs(1), true),
        (MAX_VERIFICATION_DURATION, true),
        (MAX_VERIFICATION_DURATION + Duration::from_secs(1), false),
    ] {
        assert_eq!(Lifetime::new(ttl).is_ok(), ok, "{ttl:?}");
    }
    assert_eq!(
        VerificationCodePolicy::default(),
        VerificationCodePolicy::new(8, 5, TTL).unwrap()
    );
}

#[test]
fn debug_output_hides_secrets_subjects_and_targets() {
    let issued = IssuedVerification {
        secret: "raw-secret-value".into(),
        expires_at: t0(),
    };
    let record = VerificationRecord {
        subject: subject("alice-account"),
        target: Some(target("new@example.com")),
        issued_at: t0(),
        expires_at: t0(),
    };
    let debug = format!("{issued:?} {record:?}");
    for hidden in ["raw-secret-value", "alice-account", "new@example.com"] {
        assert!(!debug.contains(hidden), "{debug}");
    }
}

#[tokio::test]
async fn deadlines_are_whole_microseconds_and_overflow_is_a_typed_error() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let ttl = lifetime(Duration::from_secs(1) + Duration::from_nanos(1));
    let issued = store
        .issue_link(&db, RESET, &subject("42"), None, ttl, t0())
        .await
        .unwrap();
    assert_eq!(
        issued.expires_at(),
        t0() + secs(1),
        "stored and returned agree"
    );
    let found = find_secret(&store, &db, RESET, issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.expires_at, issued.expires_at());
    assert!(matches!(
        store
            .issue_link(
                &db,
                RESET,
                &subject("42"),
                None,
                TTL,
                DateTime::<Utc>::MAX_UTC
            )
            .await,
        Err(VerificationError::InvalidPolicy)
    ));
    assert!(matches!(
        store
            .try_start_cooldown(
                &db,
                RESET,
                &CooldownKey::new("42"),
                TTL,
                DateTime::<Utc>::MAX_UTC
            )
            .await,
        Err(VerificationError::InvalidPolicy)
    ));
}

#[test]
fn retry_after_rounds_up_and_is_never_zero() {
    for (remaining, expected) in [
        (micros(1), 1),
        (micros(999_999), 1),
        (secs(1), 1),
        (secs(1) + micros(1), 2),
        (secs(60), 60),
        (secs(0), 1),
        (secs(-5), 1),
    ] {
        assert_eq!(retry_after_seconds(remaining), expected, "{remaining}");
    }
}

#[tokio::test]
async fn connecting_fails_on_a_missing_table_until_the_migration_runs() {
    use crate::SchemaOutdatedError as _;
    use crate::schema::{verification_cooldowns as cooldowns, verification_tokens as tokens};
    let db = bare_db().await;
    let error = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, VerificationError::SchemaOutdated(crate::SchemaGap::Table(table)) if *table == tokens::TABLE),
        "{error:?}"
    );
    assert_eq!(
        error.into_schema_gap().unwrap(),
        crate::SchemaGap::Table(tokens::TABLE)
    );
    crate::schema::create_test_table(&db, token::Entity, &[]).await;
    let error = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, VerificationError::SchemaOutdated(crate::SchemaGap::Table(table)) if *table == cooldowns::TABLE),
        "{error:?}"
    );
    crate::schema::create_test_table(&db, cooldown::Entity, &[]).await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let _ = store
        .issue_link(&db, RESET, &subject("1"), None, TTL, t0())
        .await
        .unwrap();
}

#[tokio::test]
async fn lifetimes_outside_one_second_to_thirty_days_are_rejected() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let one = &subject("1");
    for duration in [
        Duration::ZERO,
        Duration::from_millis(999),
        MAX_VERIFICATION_DURATION + Duration::from_secs(1),
        Duration::MAX,
    ] {
        assert_eq!(
            Lifetime::new(duration),
            Err(InvalidLifetime),
            "{duration:?}"
        );
    }
    for duration in [Duration::from_secs(1), MAX_VERIFICATION_DURATION] {
        let _issued = store
            .issue_link(&db, RESET, one, None, lifetime(duration), t0())
            .await
            .unwrap();
    }
    assert_eq!(Lifetime::from_secs(60).get(), Duration::from_mins(1));
    assert_eq!(
        TTL.capped_at(t0() + secs(30), t0()),
        Some(Lifetime::from_secs(30)),
        "capped by a nearer deadline"
    );
    assert_eq!(TTL.capped_at(t0() + secs(3600), t0()), Some(TTL));
    assert_eq!(TTL.capped_at(t0() + micros(999_999), t0()), None);
    assert_eq!(TTL.capped_at(t0() - secs(1), t0()), None);
}

#[tokio::test]
async fn links_store_only_the_hash_and_return_the_stored_target() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let issued = store
        .issue_link(
            &db,
            CHANGE,
            &subject("42"),
            Some(&target("new@example.com")),
            TTL,
            t0(),
        )
        .await
        .unwrap();
    assert_eq!(issued.secret().len(), 43);
    assert!(
        issued
            .secret()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    );
    assert_eq!(issued.expires_at(), t0() + secs(600));
    let rows = stored_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].contains(issued.secret()));
    assert!(rows[0].contains(&aster_forge_crypto::sha256_hex(issued.secret().as_bytes())));

    let found = find_secret(&store, &db, CHANGE, issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    let consumed = consume_secret(&store, &db, CHANGE, issued.secret(), t0() + secs(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found, consumed, "find_link does not consume");
    assert_eq!(consumed.subject, subject("42"));
    assert_eq!(consumed.target, Some(target("new@example.com")));
    assert_eq!(consumed.issued_at, t0());
    assert_eq!(consumed.expires_at, t0() + secs(600));

    // Replay, and every other rejection, is a plain `None`.
    assert_eq!(
        consume_secret(&store, &db, CHANGE, issued.secret(), t0() + secs(2))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        find_secret(&store, &db, CHANGE, issued.secret(), t0() + secs(2))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn links_are_bound_to_their_purpose_and_reject_unknown_secrets() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let issued = store
        .issue_link(&db, RESET, &subject("42"), None, TTL, t0())
        .await
        .unwrap();
    let long = "x".repeat(129);
    for (purpose, secret) in [
        (CHANGE, issued.secret()),
        (LOGIN_CODE, issued.secret()),
        (RESET, ""),
        (RESET, "unknown"),
        (RESET, long.as_str()),
        (RESET, &issued.secret()[1..]),
    ] {
        assert_eq!(
            consume_secret(&store, &db, purpose, secret, t0())
                .await
                .unwrap(),
            None
        );
    }
    // Nothing above consumed it.
    assert!(
        consume_secret(&store, &db, RESET, issued.secret(), t0())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn links_expire_exactly_at_their_deadline() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let deadline = t0() + secs(600);
    for (at, live) in [
        (deadline - micros(1), true),
        (deadline, false),
        (deadline + micros(1), false),
    ] {
        let issued = store
            .issue_link(&db, RESET, &subject("42"), None, TTL, t0())
            .await
            .unwrap();
        assert_eq!(
            find_secret(&store, &db, RESET, issued.secret(), at)
                .await
                .unwrap()
                .is_some(),
            live,
            "{at}"
        );
        assert_eq!(
            consume_secret(&store, &db, RESET, issued.secret(), at)
                .await
                .unwrap()
                .is_some(),
            live,
            "{at}"
        );
    }
    // Sub-microsecond parts of `now` are dropped, as every backend stores
    // microseconds: one nanosecond before the deadline is still the last live
    // microsecond.
    let issued = store
        .issue_link(&db, RESET, &subject("42"), None, TTL, t0())
        .await
        .unwrap();
    assert!(
        consume_secret(
            &store,
            &db,
            RESET,
            issued.secret(),
            deadline - chrono::Duration::nanoseconds(1)
        )
        .await
        .unwrap()
        .is_some()
    );
}

#[tokio::test]
async fn a_new_token_supersedes_the_previous_one_of_the_same_purpose_and_subject() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let first = store
        .issue_link(&db, CHANGE, &subject("42"), Some(&target("a@x")), TTL, t0())
        .await
        .unwrap();
    let other_subject = store
        .issue_link(&db, CHANGE, &subject("43"), Some(&target("c@x")), TTL, t0())
        .await
        .unwrap();
    let other_purpose = store
        .issue_link(&db, RESET, &subject("42"), None, TTL, t0())
        .await
        .unwrap();
    let second = store
        .issue_link(
            &db,
            CHANGE,
            &subject("42"),
            Some(&target("b@x")),
            TTL,
            t0() + secs(1),
        )
        .await
        .unwrap();
    assert_eq!(
        stored_rows(&db).await.len(),
        3,
        "one row per purpose and subject"
    );
    assert_eq!(
        consume_secret(&store, &db, CHANGE, first.secret(), t0() + secs(2))
            .await
            .unwrap(),
        None
    );
    let consumed = consume_secret(&store, &db, CHANGE, second.secret(), t0() + secs(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(consumed.target, Some(target("b@x")));
    // Other purposes and subjects are untouched.
    assert!(
        consume_secret(&store, &db, CHANGE, other_subject.secret(), t0() + secs(2))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        consume_secret(&store, &db, RESET, other_purpose.secret(), t0() + secs(2))
            .await
            .unwrap()
            .is_some()
    );
    // A consumed token is superseded by a new issue like any other.
    let third = store
        .issue_link(&db, CHANGE, &subject("42"), None, TTL, t0() + secs(3))
        .await
        .unwrap();
    let consumed = consume_secret(&store, &db, CHANGE, third.secret(), t0() + secs(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(consumed.target, None);
}

#[test]
fn entities_use_the_schema_names() {
    use crate::schema::{verification_cooldowns as cooldowns, verification_tokens as tokens};
    crate::schema::assert_entity_names(token::Entity, tokens::TABLE, tokens::COLUMNS);
    crate::schema::assert_entity_names(cooldown::Entity, cooldowns::TABLE, cooldowns::COLUMNS);
}

#[tokio::test]
async fn revoke_withdraws_only_its_own_token() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let change = store
        .issue_link(&db, CHANGE, &subject("42"), None, TTL, t0())
        .await
        .unwrap();
    let reset = store
        .issue_link(&db, RESET, &subject("42"), None, TTL, t0())
        .await
        .unwrap();
    assert!(store.revoke(&db, CHANGE, &subject("42")).await.unwrap());
    assert!(!store.revoke(&db, CHANGE, &subject("42")).await.unwrap());
    assert!(
        consume_secret(&store, &db, CHANGE, change.secret(), t0())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        consume_secret(&store, &db, RESET, reset.secret(), t0())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn codes_verify_only_for_their_subject_and_purpose() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let policy = VerificationCodePolicy::new(6, 5, TTL).unwrap();
    let issued = store
        .issue_code(
            &db,
            LOGIN_CODE,
            &subject("flow-1"),
            Some(&target("alice@example.com")),
            policy,
            t0(),
        )
        .await
        .unwrap();
    assert_eq!(issued.secret().len(), 6);
    assert!(issued.secret().bytes().all(|byte| byte.is_ascii_digit()));
    assert!(!stored_rows(&db).await[0].contains(&format!("|{}|", issued.secret())));

    // Another subject's or purpose's code check never matches it, and a code
    // is not a link.
    assert!(
        store
            .consume_code(&db, LOGIN_CODE, &subject("flow-2"), issued.secret(), t0())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .consume_code(&db, RESET, &subject("flow-1"), issued.secret(), t0())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        consume_secret(&store, &db, LOGIN_CODE, issued.secret(), t0())
            .await
            .unwrap()
            .is_none()
    );
    let consumed = store
        .consume_code(&db, LOGIN_CODE, &subject("flow-1"), issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(consumed.target, Some(target("alice@example.com")));
    assert!(
        store
            .consume_code(&db, LOGIN_CODE, &subject("flow-1"), issued.secret(), t0())
            .await
            .unwrap()
            .is_none(),
        "single use"
    );
}

#[tokio::test]
async fn links_cannot_be_consumed_as_codes() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let issued = store
        .issue_link(&db, LOGIN_CODE, &subject("flow-1"), None, TTL, t0())
        .await
        .unwrap();
    assert!(
        store
            .consume_code(&db, LOGIN_CODE, &subject("flow-1"), issued.secret(), t0())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        consume_secret(&store, &db, LOGIN_CODE, issued.secret(), t0())
            .await
            .unwrap()
            .is_some()
    );
}

/// The budget counts every try: `max_attempts - 1` misses still leave the
/// right code working, `max_attempts` misses exhaust it.
#[tokio::test]
async fn code_attempts_are_counted_up_to_the_budget() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    for attempts in [1_u8, 3, 5] {
        let policy = VerificationCodePolicy::new(6, attempts, TTL).unwrap();
        for misses in [attempts - 1, attempts] {
            let issued = store
                .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
                .await
                .unwrap();
            let wrong = if issued.secret() == "000000" {
                "000001"
            } else {
                "000000"
            };
            for index in 0..misses {
                // Malformed input spends an attempt too.
                let guess = if index % 2 == 0 { wrong } else { "12a" };
                assert!(
                    store
                        .consume_code(&db, LOGIN_CODE, &flow, guess, t0())
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            assert_eq!(
                store
                    .consume_code(&db, LOGIN_CODE, &flow, issued.secret(), t0())
                    .await
                    .unwrap()
                    .is_some(),
                misses < attempts,
                "{attempts} attempts, {misses} misses"
            );
        }
    }
}

#[tokio::test]
async fn code_expiry_and_supersession_match_links() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    let policy = VerificationCodePolicy::default();
    let deadline = t0() + secs(600);
    for (at, live) in [(deadline - micros(1), true), (deadline, false)] {
        let issued = store
            .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
            .await
            .unwrap();
        assert_eq!(
            store
                .consume_code(&db, LOGIN_CODE, &flow, issued.secret(), at)
                .await
                .unwrap()
                .is_some(),
            live
        );
    }
    let first = store
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap();
    let second = store
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap();
    if first.secret() != second.secret() {
        assert!(
            store
                .consume_code(&db, LOGIN_CODE, &flow, first.secret(), t0())
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(
        store
            .consume_code(&db, LOGIN_CODE, &flow, second.secret(), t0())
            .await
            .unwrap()
            .is_some()
    );
}

/// The read finds the token, a concurrent consumer wins, and the first
/// consumer's fenced update matches nothing: exactly one `Some`.
#[tokio::test]
async fn concurrent_link_consumption_has_exactly_one_winner() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let issued = store
        .issue_link(&db, CHANGE, &subject("42"), Some(&target("a@x")), TTL, t0())
        .await
        .unwrap();
    // Both consumers found the live link before either consumed it.
    let first = found_secret(&store, &db, CHANGE, issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    let second = found_secret(&store, &db, CHANGE, issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .consume_link(&db, second, t0())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .consume_link(&db, first, t0())
            .await
            .unwrap()
            .is_none()
    );
}

/// A re-issue between the lookup and the consumption moves the issue fence:
/// the found link is not consumed and the new one stays live.
#[tokio::test]
async fn a_reissue_racing_a_consumption_wins_and_keeps_the_new_token_live() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let old = store
        .issue_link(&db, CHANGE, &subject("42"), Some(&target("a@x")), TTL, t0())
        .await
        .unwrap()
        .into_secret();
    let found = found_secret(&store, &db, CHANGE, &old, t0())
        .await
        .unwrap()
        .unwrap();
    let reissued = store
        .issue_link(&db, CHANGE, &subject("42"), Some(&target("b@x")), TTL, t0())
        .await
        .unwrap();
    assert_eq!(store.consume_link(&db, found, t0()).await.unwrap(), None);
    let consumed = consume_secret(&store, &db, CHANGE, reissued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(consumed.target, Some(target("b@x")), "never the old target");
}

#[tokio::test]
async fn concurrent_correct_codes_have_exactly_one_winner_and_spend_nothing() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    let policy = VerificationCodePolicy::new(6, 2, TTL).unwrap();
    let code = store
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap()
        .into_secret();

    let scenario = Scenario::new();
    let after_read = scenario.arm("verification.consume.after_read").unwrap();
    let first = scenario.spawn("first", {
        let (db, store, flow, code) = (db.clone(), store.clone(), flow.clone(), code.clone());
        async move {
            store
                .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
                .await
        }
    });
    let paused = after_read.reached().await.unwrap();
    after_read.pass(1);
    let second = scenario
        .spawn("second", {
            let (db, store, flow, code) = (db.clone(), store.clone(), flow.clone(), code.clone());
            async move {
                store
                    .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
                    .await
            }
        })
        .join()
        .await
        .unwrap()
        .unwrap();
    paused.release();
    assert!(second.is_some());
    assert!(first.join().await.unwrap().unwrap().is_none());
    assert!(
        stored_rows(&db).await[0].ends_with("|2"),
        "the loser spent no attempt"
    );
}

#[tokio::test]
async fn a_rolled_back_rejection_refunds_the_attempt_so_products_must_commit_it() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    let policy = VerificationCodePolicy::new(6, 1, TTL).unwrap();
    let code = store
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap()
        .into_secret();
    let wrong = if code == "000000" { "000001" } else { "000000" };
    // Rolled back: the miss is refunded (the documented hazard).
    let rolled_back: Result<(), DbError> = with_transaction(&db, async |txn| {
        assert!(
            store
                .consume_code(txn, LOGIN_CODE, &flow, wrong, t0())
                .await
                .unwrap()
                .is_none()
        );
        Err(DbError::database_operation("product rolled back"))
    })
    .await;
    assert!(rolled_back.is_err());
    assert!(stored_rows(&db).await[0].ends_with("|1"));
    // Committed: the miss sticks and exhausts the single attempt.
    with_transaction(&db, async |txn| {
        assert!(
            store
                .consume_code(txn, LOGIN_CODE, &flow, wrong, t0())
                .await
                .unwrap()
                .is_none()
        );
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    assert!(
        store
            .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn cooldowns_allow_once_then_report_the_remaining_time_until_exactly_the_end() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let cooldown = Lifetime::from_secs(60);
    let alice = CooldownKey::new("alice@example.com");
    let start = |at| store.try_start_cooldown(&db, RESET, &alice, cooldown, at);
    assert_eq!(start(t0()).await.unwrap(), CooldownDecision::Allowed);
    for (at, retry_after) in [
        (t0(), 60),
        (t0() + micros(1), 60),
        (t0() + secs(1), 59),
        (t0() + secs(59), 1),
        (t0() + secs(60) - micros(1), 1),
    ] {
        assert_eq!(
            start(at).await.unwrap(),
            CooldownDecision::CoolingDown {
                retry_after_seconds: retry_after
            },
            "{at}"
        );
    }
    // Refusals did not extend it: it ends exactly at t0 + 60s.
    assert_eq!(
        start(t0() + secs(60)).await.unwrap(),
        CooldownDecision::Allowed
    );
    assert_eq!(
        start(t0() + secs(61)).await.unwrap(),
        CooldownDecision::CoolingDown {
            retry_after_seconds: 59
        }
    );
    assert_eq!(
        start(t0() + secs(200)).await.unwrap(),
        CooldownDecision::Allowed
    );
}

#[tokio::test]
async fn cooldowns_are_isolated_by_purpose_and_subject_and_store_no_subject() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let cooldown = Lifetime::from_secs(60);
    for (purpose, subject) in [
        (RESET, "alice@example.com"),
        (RESET, "bob@example.com"),
        (RESET, "Alice@example.com"),
        (CHANGE, "alice@example.com"),
        (RESET, "42"),
    ] {
        assert_eq!(
            store
                .try_start_cooldown(&db, purpose, &CooldownKey::new(subject), cooldown, t0())
                .await
                .unwrap(),
            CooldownDecision::Allowed,
            "{purpose:?} {subject}"
        );
    }
    let rows: Vec<String> = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT subject_digest FROM aster_forge_verification_cooldowns",
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).unwrap())
        .collect();
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row.len() == 64 && !row.contains('@')));
}

#[tokio::test]
async fn a_rolled_back_transaction_cancels_its_cooldown_start() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let cooldown = Lifetime::from_secs(60);
    let result: Result<(), DbError> = with_transaction(&db, async |txn| {
        assert_eq!(
            store
                .try_start_cooldown(txn, RESET, &CooldownKey::new("42"), cooldown, t0())
                .await
                .unwrap(),
            CooldownDecision::Allowed
        );
        Err(DbError::database_operation("send failed"))
    })
    .await;
    assert!(result.is_err());
    assert_eq!(
        store
            .try_start_cooldown(
                &db,
                RESET,
                &CooldownKey::new("42"),
                cooldown,
                t0() + secs(1)
            )
            .await
            .unwrap(),
        CooldownDecision::Allowed
    );
}

/// The winner pauses between its upsert and its read-back; a racer inside
/// the cooldown is refused with the winner's remaining time, and the winner
/// still recognizes its own start.
#[tokio::test]
async fn a_racer_during_the_winners_read_back_is_refused() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let cooldown = Lifetime::from_secs(60);
    let scenario = Scenario::new();
    let after_upsert = scenario.arm("verification.cooldown.after_upsert").unwrap();
    let first = scenario.spawn("first", {
        let (db, store) = (db.clone(), store.clone());
        async move {
            store
                .try_start_cooldown(
                    &db,
                    RESET,
                    &CooldownKey::new("alice@example.com"),
                    cooldown,
                    t0(),
                )
                .await
        }
    });
    let paused = after_upsert.reached().await.unwrap();
    after_upsert.pass(1);
    let second = scenario
        .spawn("second", {
            let (db, store) = (db.clone(), store.clone());
            async move {
                store
                    .try_start_cooldown(
                        &db,
                        RESET,
                        &CooldownKey::new("alice@example.com"),
                        cooldown,
                        t0() + secs(1),
                    )
                    .await
            }
        })
        .join()
        .await
        .unwrap()
        .unwrap();
    paused.release();
    assert_eq!(
        second,
        CooldownDecision::CoolingDown {
            retry_after_seconds: 59
        }
    );
    assert_eq!(
        first.join().await.unwrap().unwrap(),
        CooldownDecision::Allowed
    );
}

/// Outside a transaction a stalled winner can be overtaken once its own
/// cooldown ended: the later start wins and the stalled one reports a refusal,
/// so one period never has two allowed starts.
#[tokio::test]
async fn a_stalled_start_overtaken_after_its_period_reports_a_refusal() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let cooldown = Lifetime::from_secs(60);
    let scenario = Scenario::new();
    let after_upsert = scenario.arm("verification.cooldown.after_upsert").unwrap();
    let stalled = scenario.spawn("stalled", {
        let (db, store) = (db.clone(), store.clone());
        async move {
            store
                .try_start_cooldown(
                    &db,
                    RESET,
                    &CooldownKey::new("alice@example.com"),
                    cooldown,
                    t0(),
                )
                .await
        }
    });
    let paused = after_upsert.reached().await.unwrap();
    after_upsert.pass(1);
    let later = scenario
        .spawn("later", {
            let (db, store) = (db.clone(), store.clone());
            async move {
                store
                    .try_start_cooldown(
                        &db,
                        RESET,
                        &CooldownKey::new("alice@example.com"),
                        cooldown,
                        t0() + secs(60),
                    )
                    .await
            }
        })
        .join()
        .await
        .unwrap()
        .unwrap();
    paused.release();
    assert_eq!(later, CooldownDecision::Allowed);
    assert_eq!(
        stalled.join().await.unwrap().unwrap(),
        CooldownDecision::CoolingDown {
            retry_after_seconds: 60
        },
        "capped at one period, not the takeover's period plus the stall"
    );
}

#[tokio::test]
async fn many_concurrent_cooldown_starts_allow_exactly_one() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let cooldown = Lifetime::from_secs(60);
    let attempts = (0..16).map(|_| {
        let (db, store) = (db.clone(), store.clone());
        tokio::spawn(async move {
            store
                .try_start_cooldown(
                    &db,
                    RESET,
                    &CooldownKey::new("alice@example.com"),
                    cooldown,
                    t0(),
                )
                .await
                .unwrap()
        })
    });
    let decisions = futures::future::join_all(attempts).await;
    let allowed = decisions
        .into_iter()
        .filter(|decision| *decision.as_ref().unwrap() == CooldownDecision::Allowed)
        .count();
    assert_eq!(allowed, 1);
}

#[tokio::test]
async fn cleanup_removes_exactly_what_ended() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let ttl = Lifetime::from_secs(60);
    for (index, purpose) in [RESET, CHANGE].into_iter().enumerate() {
        let _issued = store
            .issue_link(
                &db,
                purpose,
                &subject("42"),
                None,
                ttl,
                t0() + secs(i64::try_from(index).unwrap()),
            )
            .await
            .unwrap();
        let _decision = store
            .try_start_cooldown(
                &db,
                purpose,
                &CooldownKey::new("42"),
                ttl,
                t0() + secs(i64::try_from(index).unwrap()),
            )
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .delete_expired(&db, t0() + secs(60) - micros(1))
            .await
            .unwrap(),
        0
    );
    assert_eq!(store.delete_expired(&db, t0() + secs(60)).await.unwrap(), 2);
    assert_eq!(store.delete_expired(&db, t0() + secs(61)).await.unwrap(), 2);
    assert_eq!(stored_rows(&db).await, Vec::<String>::new());
}

#[tokio::test]
async fn find_pending_reports_only_the_live_token_of_its_owner() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let owner = subject("42");
    assert_eq!(
        store.find_pending(&db, CHANGE, &owner, t0()).await.unwrap(),
        None
    );
    let issued = store
        .issue_link(&db, CHANGE, &owner, Some(&target("new@x")), TTL, t0())
        .await
        .unwrap();
    let pending = store
        .find_pending(&db, CHANGE, &owner, t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.target, Some(target("new@x")));
    assert_eq!(
        store.find_pending(&db, RESET, &owner, t0()).await.unwrap(),
        None
    );
    assert_eq!(
        store
            .find_pending(&db, CHANGE, &subject("43"), t0())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .find_pending(&db, CHANGE, &owner, t0() + secs(600))
            .await
            .unwrap(),
        None,
        "expired at the deadline"
    );
    let _ = consume_secret(&store, &db, CHANGE, issued.secret(), t0())
        .await
        .unwrap();
    assert_eq!(
        store.find_pending(&db, CHANGE, &owner, t0()).await.unwrap(),
        None
    );
    // A code whose attempts ran out is not pending.
    let policy = VerificationCodePolicy::new(6, 1, TTL).unwrap();
    let code = store
        .issue_code(&db, LOGIN_CODE, &owner, None, policy, t0())
        .await
        .unwrap();
    assert!(
        store
            .find_pending(&db, LOGIN_CODE, &owner, t0())
            .await
            .unwrap()
            .is_some()
    );
    let wrong = if code.secret() == "000000" {
        "000001"
    } else {
        "000000"
    };
    let _ = store
        .consume_code(&db, LOGIN_CODE, &owner, wrong, t0())
        .await
        .unwrap();
    assert_eq!(
        store
            .find_pending(&db, LOGIN_CODE, &owner, t0())
            .await
            .unwrap(),
        None
    );
}

/// A binding rides with the target in the record and never in the secret.
#[tokio::test]
async fn bindings_are_stored_with_the_target() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let bound = target("new@x").with_binding("old@x").unwrap();
    assert!(target("a").with_binding("x".repeat(513)).is_err());
    assert!(target("a").with_binding("a\0b").is_err());
    let issued = store
        .issue_link(&db, CHANGE, &subject("42"), Some(&bound), TTL, t0())
        .await
        .unwrap();
    let record = consume_secret(&store, &db, CHANGE, issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    let stored = record.target.unwrap();
    assert_eq!(stored.as_str(), "new@x");
    assert_eq!(stored.binding(), Some("old@x"));
    // A re-issue without a binding clears it.
    let issued = store
        .issue_link(&db, CHANGE, &subject("42"), Some(&target("n")), TTL, t0())
        .await
        .unwrap();
    let record = find_secret(&store, &db, CHANGE, issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.target.unwrap().binding(), None);
}

#[tokio::test]
async fn a_table_missing_a_column_is_a_typed_schema_error() {
    use crate::schema::verification_tokens as tokens;
    let db = bare_db().await;
    db.execute_unprepared(
        "CREATE TABLE aster_forge_verification_tokens (purpose TEXT, subject TEXT, kind TEXT, \
         token_hash TEXT, target TEXT, attempts_left INTEGER, issued_at TEXT, \
         expires_at TEXT, consumed_at TEXT)",
    )
    .await
    .unwrap();
    crate::schema::create_test_table(&db, cooldown::Entity, &[]).await;
    let error = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            VerificationError::SchemaOutdated(crate::SchemaGap::Columns { table, columns })
                if *table == tokens::TABLE && *columns == [tokens::BINDING, tokens::ISSUE_ID]
        ),
        "{error:?}"
    );
}

/// A re-issue that drew the same code between a consumer's read and its
/// update is not consumed with the old record's target.
#[tokio::test]
async fn a_reissued_identical_code_is_not_consumed_by_a_stale_read() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    let policy = VerificationCodePolicy::new(6, 3, TTL).unwrap();
    let code = store
        .issue_code(&db, LOGIN_CODE, &flow, Some(&target("old@x")), policy, t0())
        .await
        .unwrap()
        .into_secret();
    let scenario = Scenario::new();
    let after_read = scenario.arm("verification.consume.after_read").unwrap();
    let consumer = scenario.spawn("consumer", {
        let (db, store, flow, code) = (db.clone(), store.clone(), flow.clone(), code.clone());
        async move {
            store
                .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
                .await
        }
    });
    let paused = after_read.reached().await.unwrap();
    // The re-issue drew the same code at the same instant: same hash and
    // issue time, a new issue id and target.
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "UPDATE aster_forge_verification_tokens SET target = ?, issue_id = ?",
        ["new@x".into(), "f".repeat(32).into()],
    ))
    .await
    .unwrap();
    paused.release();
    assert_eq!(consumer.join().await.unwrap().unwrap(), None);
    let record = store
        .consume_code(&db, LOGIN_CODE, &flow, &code, t0() + secs(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.target, Some(target("new@x")));
}

/// A miss checked against the old code does not charge a code re-issued
/// between the read and the write.
#[tokio::test]
async fn a_miss_against_a_replaced_code_does_not_charge_the_new_one() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    let policy = VerificationCodePolicy::new(6, 1, TTL).unwrap();
    let code = store
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap()
        .into_secret();
    let wrong = if code == "000000" { "000001" } else { "000000" };
    let scenario = Scenario::new();
    let after_read = scenario.arm("verification.consume.after_read").unwrap();
    let guess = scenario.spawn("guess", {
        let (db, store, flow) = (db.clone(), store.clone(), flow.clone());
        async move {
            store
                .consume_code(&db, LOGIN_CODE, &flow, wrong, t0())
                .await
        }
    });
    let paused = after_read.reached().await.unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "UPDATE aster_forge_verification_tokens SET issue_id = ?",
        ["e".repeat(32).into()],
    ))
    .await
    .unwrap();
    paused.release();
    assert_eq!(guess.join().await.unwrap().unwrap(), None);
    assert!(
        store
            .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
            .await
            .unwrap()
            .is_some(),
        "the single attempt of the re-issued code is intact"
    );
}

/// The cooldown statements name the table from `schema`, the one source.
#[test]
fn the_cooldown_statement_uses_the_schema_name() {
    use crate::schema::verification_cooldowns as cooldowns;
    for backend in [
        DatabaseBackend::Sqlite,
        DatabaseBackend::Postgres,
        DatabaseBackend::MySql,
    ] {
        let statement = cooldown_upsert(backend, RESET, "digest", t0(), "holder", t0());
        assert!(
            statement
                .sql
                .contains(&format!("INSERT INTO {} ", cooldowns::TABLE)),
            "{}",
            statement.sql
        );
    }
}

#[tokio::test]
async fn link_secrets_parse_only_the_issued_shape_and_debug_hides_values() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let issued = store
        .issue_link(&db, RESET, &subject("42"), Some(&target("a@x")), TTL, t0())
        .await
        .unwrap();
    assert!(LinkSecret::parse(issued.secret()).is_some());
    let too_long = format!("{}A", issued.secret());
    let wrong_char = format!("{}=", &issued.secret()[1..]);
    for malformed in ["", "short", too_long.as_str(), wrong_char.as_str()] {
        assert!(LinkSecret::parse(malformed).is_none(), "{malformed:?}");
    }
    let found = found_secret(&store, &db, RESET, issued.secret(), t0())
        .await
        .unwrap()
        .unwrap();
    for debug in [
        format!("{:?}", LinkSecret::parse(issued.secret()).unwrap()),
        format!("{:?}", CooldownKey::new("alice@example.com")),
        format!("{found:?}"),
    ] {
        assert!(!debug.contains(issued.secret()), "{debug}");
        assert!(!debug.contains("alice"), "{debug}");
        assert!(!debug.contains(&link_hash(issued.secret())), "{debug}");
    }
}

/// Codes are stored under a keyed hash: the stored value is not the plain
/// SHA-256 of the code's input, a store with another key cannot verify the
/// code, and a key under 32 bytes is refused.
#[tokio::test]
async fn code_hashes_are_keyed() {
    let db = db().await;
    let store = VerificationStore::connect(&db, test_code_key())
        .await
        .unwrap();
    let flow = subject("flow-1");
    let policy = VerificationCodePolicy::new(6, 5, TTL).unwrap();
    let code = store
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap()
        .into_secret();
    let stored = stored_rows(&db).await[0].clone();
    let unkeyed = aster_forge_crypto::sha256_hex(
        format!("code\n{}\n{}\n{code}", LOGIN_CODE.as_str(), flow.as_str()).as_bytes(),
    );
    assert!(!stored.contains(&unkeyed), "the hash is keyed");
    let other = VerificationStore::connect(&db, CodeHashKey::new(vec![8_u8; 32]).unwrap())
        .await
        .unwrap();
    assert_eq!(
        other
            .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
            .await
            .unwrap(),
        None
    );
    assert!(
        store
            .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
            .await
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        CodeHashKey::new(vec![1_u8; 31]),
        Err(VerificationError::InvalidCodeHashKey)
    ));
    assert_eq!(format!("{:?}", test_code_key()), "CodeHashKey(..)");
}

/// The default key is derived from the master key: the same master key gives
/// the same key (instances agree), another label or master key another one,
/// and nothing of it shows in `Debug`.
#[tokio::test]
async fn derived_code_keys_are_deterministic_and_labelled() {
    let master = aster_forge_crypto::MasterKey::generate();
    let db = db().await;
    let issuing = VerificationStore::connect(&db, CodeHashKey::derive(&master))
        .await
        .unwrap();
    let checking = VerificationStore::connect(&db, CodeHashKey::derive(&master))
        .await
        .unwrap();
    let flow = subject("flow-1");
    let policy = VerificationCodePolicy::new(6, 5, TTL).unwrap();
    let code = issuing
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap()
        .into_secret();
    assert!(
        checking
            .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
            .await
            .unwrap()
            .is_some()
    );
    let derived = master.derive_subkey(CODE_HASH_KEY_LABEL);
    assert_ne!(
        *derived,
        *master.derive_subkey("aster-forge/verification-code-hash/v2")
    );
    let other = VerificationStore::connect(
        &db,
        CodeHashKey::derive(&aster_forge_crypto::MasterKey::generate()),
    )
    .await
    .unwrap();
    let code = issuing
        .issue_code(&db, LOGIN_CODE, &flow, None, policy, t0())
        .await
        .unwrap()
        .into_secret();
    assert!(
        other
            .consume_code(&db, LOGIN_CODE, &flow, &code, t0())
            .await
            .unwrap()
            .is_none()
    );
    let debug = format!("{:?} {issuing:?}", CodeHashKey::derive(&master));
    assert!(!debug.contains(&aster_forge_crypto::bytes_to_hex(derived.as_slice())));
    assert!(!debug.contains(master.expose_secret()));
}

/// Startup collects every store's gap into one error, and passes stores that connected.
#[cfg(feature = "external-auth-flows")]
#[tokio::test]
async fn schema_gaps_collect_every_store_that_cannot_connect() {
    use crate::external_auth::ExternalAuthFlowStore;
    use crate::schema::{external_auth_login_flows, verification_tokens as tokens};
    let db = bare_db().await;
    let mut gaps = crate::SchemaGaps::default();
    let verification = gaps
        .check(VerificationStore::connect(&db, test_code_key()).await)
        .unwrap();
    let external = gaps
        .check(ExternalAuthFlowStore::connect(&db).await)
        .unwrap();
    assert!(verification.is_none() && external.is_none());
    let error = gaps.finish().unwrap_err();
    assert_eq!(
        error.gaps(),
        [
            crate::SchemaGap::Table(tokens::TABLE),
            crate::SchemaGap::Table(external_auth_login_flows::TABLE),
        ]
    );
    assert!(error.to_string().contains("run the Forge migrations"));

    crate::schema::create_test_table(&db, token::Entity, &[]).await;
    crate::schema::create_test_table(&db, cooldown::Entity, &[]).await;
    let mut gaps = crate::SchemaGaps::default();
    let verification = gaps
        .check(VerificationStore::connect(&db, test_code_key()).await)
        .unwrap();
    assert!(verification.is_some());
    gaps.finish().unwrap();
}
